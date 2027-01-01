//! Document models share one typed editor per tab or named surface. Only
//! the verified part tree crosses from an OTalk picture to that editor.

mod catalog;
mod validate;

use super::documents::{Binding, Workspace};
use crate::{Foundation, bridge::Window, controls::Props as _};
use anyhow::{Result, ensure};
use olo_kit::{Cx, Element, Menu, WindowCx, parts::Part};
use otalk_lang::{Program, ast::Sort, bindings::Control, emit::Op, library::document_kind};
use otalk_runtime::{Node, View};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashSet},
    rc::Rc,
    sync::Arc,
};

pub(super) fn preview_icon(provider: &str, command: &str, icon: &str) -> Option<&'static str> {
    let spec = catalog::PROVIDERS.iter().find(|p| p.id == provider)?;
    spec.tools.iter().find_map(|&(action, name, _)| (action == command && name == icon).then_some(name))
}

pub(super) fn primary_id(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "SheetEditor" => "sheet",
        "WaveEditor" => "editor",
        "VectorCanvas" => "drawing",
        "ComparisonView" => "comparison",
        "DatabaseBrowser" | "FontBrowser" => "browser",
        "PaintCanvas" => "canvas",
        _ => return None,
    })
}

// This chooses the full document window (tabs, drops, recent files).
// A mixed window hosts its editors separately. Never run a second copy
// of a program to probe its layout. The live tree and the grant are
// checked independently before any of these views can be created.
pub(crate) fn primary_document(program: &Program) -> Option<Foundation> {
    #[derive(Clone, Copy, Hash, PartialEq, Eq)]
    enum In {
        Root,
        Panel,
        Workspace,
        Pane,
        Tools,
        Model,
    }
    let mut pending = vec![(program.view?, In::Root)];
    let mut seen = HashSet::new();
    let mut found = None;
    let mut declared = false;
    while let Some((f, context)) = pending.pop() {
        if !seen.insert((f, context)) {
            continue;
        }
        let mut stack = vec![context];
        for op in &program.funcs[f as usize].ops {
            let at = *stack.last()?;
            match *op {
                Op::Call(next) if program.funcs[next as usize].sort == Some(Sort::View) => pending.push((next, at)),
                Op::Close => {
                    stack.pop()?;
                }
                Op::NextInt(..) | Op::NextItem(..) | Op::NextEntry(..) if !matches!(at, In::Tools | In::Model) => return None,
                Op::Element(i) => {
                    let kind = Control::from_index(program.tables.elements[i as usize].element)?.name();
                    let next = match (at, kind) {
                        (In::Root, "Commands" | "WindowStyle") => In::Tools,
                        (In::Root, "Panel") => In::Panel,
                        (In::Root, "Workspace") => In::Workspace,
                        (In::Panel | In::Workspace, "Toolbar") => In::Tools,
                        (In::Workspace, "Pane") => In::Pane,
                        (In::Root | In::Panel | In::Pane, "DocumentModel") if !declared => {
                            declared = true;
                            In::Model
                        }
                        (In::Model, _) => {
                            if let Some(provider) = catalog::PROVIDERS.iter().find(|p| p.primary == kind)
                                && found.replace(provider.host).is_some_and(|other| other != provider.host)
                            {
                                return None;
                            }
                            In::Model
                        }
                        (In::Tools | In::Pane, "Button" | "Text" | "Icon" | "Help" | "Line" | "Space" | "Check" | "Switch" | "Choices" | "Slider") => In::Tools,
                        _ => return None,
                    };
                    stack.push(next);
                }
                _ => {}
            }
        }
    }
    found
}

#[derive(Default, Clone)]
pub(crate) struct DocumentModels {
    trees: Arc<BTreeMap<String, Arc<Part>>>,
    pending: BTreeMap<String, Hold>,
    // Only the trusted window supplies these, after it verifies the
    // handoff belongs to this installation, revision and window.
    pub(crate) resumed: std::collections::BTreeSet<(String, String)>,
}

#[derive(Clone, Copy)]
enum Hold {
    Access,
    Unsaved,
}

impl DocumentModels {
    // A panel that the user collapsed can be absent from this frame.
    // Follow view calls back to the enclosing DocumentModel once per
    // program. Two sheets in one app can offer different inspectors.
    pub(crate) fn inspectors(program: &Program) -> BTreeSet<(u32, u32, &'static str)> {
        #[derive(Clone, Copy)]
        enum Owner {
            View(usize),
            Model(u32, u32),
        }
        let mut result = BTreeSet::new();
        let mut callers = vec![Vec::new(); program.funcs.len()];
        let mut pending = Vec::new();
        for (index, code) in program.funcs.iter().enumerate() {
            if code.sort != Some(Sort::View) && program.view != Some(index as u32) {
                continue;
            }
            let mut stack = Vec::new();
            for (pc, op) in code.ops.iter().enumerate() {
                let owner = stack.last().copied().unwrap_or(Owner::View(index));
                match *op {
                    Op::Call(next) if program.funcs[next as usize].sort == Some(Sort::View) => callers[next as usize].push(owner),
                    Op::Close => {
                        stack.pop();
                    }
                    Op::Element(i) => {
                        let Some(control) = Control::from_index(program.tables.elements[i as usize].element) else { continue };
                        let mut child = owner;
                        match control.name() {
                            "DocumentModel" => {
                                let span = code.spans.get(pc).copied().unwrap_or(code.at);
                                child = Owner::Model(span.start, span.end);
                            }
                            "AudioInspector" => pending.push((owner, "recorder")),
                            "SheetInspector" => pending.push((owner, "tables")),
                            _ => {}
                        }
                        stack.push(child);
                    }
                    _ => {}
                }
            }
        }
        let mut seen = HashSet::new();
        while let Some((owner, provider)) = pending.pop() {
            match owner {
                Owner::Model(start, end) => {
                    result.insert((start, end, provider));
                }
                Owner::View(index) if seen.insert((index, provider)) => {
                    pending.extend(callers[index].iter().map(|&parent| (parent, provider)));
                }
                _ => {}
            }
        }
        result
    }

    pub(crate) fn read(view: &View, inspectors: &BTreeSet<(u32, u32, &'static str)>) -> Result<Self> {
        fn visit(nodes: &[Node], safe: bool, inspectors: &BTreeSet<(u32, u32, &'static str)>, trees: &mut BTreeMap<String, Arc<Part>>) -> Result<()> {
            for n in nodes {
                if n.flag("away") {
                    continue;
                }
                ensure!(n.kind != "SavedLogin", "Put SavedLogin in DisplayLogin or in DatabaseStart with server enabled.");
                let model = if n.kind == "DocumentModel" { Some(validate::read(n)) } else { super::service_model(n) };
                if let Some(model) = model {
                    ensure!(safe && !n.flag("hidden") && !n.flag("disabled"), "Put a native model in a visible layout without gestures or actions on its parents.");
                    ensure!(trees.len() < 16, "Use at most 16 native models in one window.");
                    let mut tree = model?;
                    if n.kind == "DocumentModel" {
                        // The runtime keeps only validated script properties.
                        // Supply this menu hint solely on the native part.
                        if let Some(provider) = ["recorder", "tables"].into_iter().find(|id| *id == tree.string("provider")) {
                            let supported = inspectors.contains(&(n.start, n.end, provider));
                            Arc::make_mut(&mut tree).props.insert("hasInspector".into(), Value::Bool(supported));
                        }
                    } else {
                        let id = tree.string("provider");
                        ensure!(!id.is_empty() && !trees.values().any(|other| other.string("provider") == id), "Use one {id} service in this window.");
                    }
                    ensure!(trees.insert(n.key.clone(), tree).is_none(), "Give each native model a different id.");
                } else if !n.children.is_empty() {
                    let safe = safe
                        && !n.flag("hidden")
                        && !n.flag("disabled")
                        && n.callbacks.is_empty()
                        && matches!(n.kind.as_str(), "Row" | "Column" | "Panel" | "Workspace" | "Pane" | "Section" | "Split" | "Form")
                        && n.props.iter().all(|(key, v)| !matches!(key.as_str(), "drag" | "context") && (!key.starts_with("margin") || v.as_f64().is_some_and(|v| v >= 0.)));
                    visit(&n.children, safe, inspectors, trees)?;
                }
            }
            Ok(())
        }
        let mut trees = BTreeMap::new();
        visit(&view.nodes, true, inspectors, &mut trees)?;
        Ok(Self { trees: Arc::new(trees), ..Default::default() })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.trees.is_empty()
    }

    pub(crate) fn primary_key(&self, host: Foundation) -> Option<&str> {
        let kind = host.workspace()?;
        let matches = |p: &Part| p.kind == "DocumentModel" && document_kind(p.string("provider")) == Some(kind);
        let id = primary_id(kind)?;
        if self.trees.get(id).is_some_and(|p| matches(p)) {
            return Some(id);
        }
        // An independent app with one editor may choose a different
        // stable id. Never guess between multiple eligible surfaces.
        let mut candidates = self.all().filter(|(_, tree)| matches(tree));
        let (key, _) = candidates.next()?;
        candidates.next().is_none().then_some(key)
    }

    pub(crate) fn registered_key(&self, host: Foundation, key: &str) -> bool {
        host.workspace().and_then(primary_id) == Some(key) && self.primary_key(host) == Some(key)
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = (&str, &Arc<Part>)> {
        self.trees.iter().map(|(key, tree)| (key.as_str(), tree))
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Arc<Part>> {
        if self.pending(key) { None } else { self.trees.get(key) }
    }

    pub(crate) fn pending(&self, key: &str) -> bool {
        self.pending.contains_key(key)
    }

    pub(super) fn service_pending(&self, provider: &str) -> bool {
        self.pending.keys().any(|key| self.trees.get(key).is_some_and(|tree| tree.string("provider") == provider))
    }

    pub(crate) fn reserved(&self, key: &str) -> bool {
        matches!(self.pending.get(key), Some(Hold::Unsaved))
    }

    pub(crate) fn withhold(&mut self, key: &str, reserved: bool) {
        self.pending.insert(key.to_owned(), if reserved { Hold::Unsaved } else { Hold::Access });
    }
}

pub(crate) struct DocumentSurface {
    editor: Workspace,
    live: Rc<RefCell<Option<Arc<()>>>>,
    tree: Arc<Part>,
    mode: String,
}

impl DocumentSurface {
    pub(crate) fn provider(node: &Node) -> Option<Foundation> {
        validate::provider(node).map(|p| p.host)
    }

    pub(crate) fn mount(node: &Node, tree: &Arc<Part>, saved: Option<&Value>, cx: &mut Cx<Window>) -> Self {
        let host = Self::provider(node).expect("checked document provider");
        let live = Rc::new(RefCell::new(Some(Arc::new(()))));
        let route = Binding::Model(node.key.clone(), Rc::downgrade(&live));
        let editor = Workspace::mount(host, route, saved, cx);
        editor.set_composition(Some(tree.clone()), cx);
        let mode = node.string("mode");
        editor.configure(mode, cx);
        Self { editor, live, tree: tree.clone(), mode: mode.into() }
    }

    /// A hidden document can still need a save decision. Keep its
    /// private buffer alive across restarts, with no event route or
    /// script layout until the same model returns to the picture.
    pub(super) fn resume_hidden(key: &str, id: &str, state: &Value, cx: &mut Cx<Window>) -> Option<Self> {
        let host = catalog::PROVIDERS.iter().find(|p| p.id == id)?.host;
        state.get(host.workspace()?)?.as_object()?;
        let live = Rc::new(RefCell::new(None));
        let route = Binding::Model(key.to_owned(), Rc::downgrade(&live));
        let editor = Workspace::mount(host, route, Some(state), cx);
        editor.suspend(cx);
        let tree = Arc::new(Part { key: key.to_owned(), ..Default::default() });
        Some(Self { editor, live, tree, mode: String::new() })
    }

    pub(crate) fn matches(&self, node: &Node) -> bool {
        node.key == self.tree.key && node.kind == "DocumentModel" && document_kind(node.string("provider")) == Some(self.editor.kind())
    }

    pub(crate) fn sync(&mut self, node: &Node, tree: &Arc<Part>, cx: &mut Cx<Window>) {
        if !self.matches(node) {
            return;
        }
        self.live.borrow_mut().get_or_insert_with(|| Arc::new(()));
        if &self.tree != tree {
            self.tree = tree.clone();
            self.editor.set_composition(Some(self.tree.clone()), cx);
        }
        let mode = node.string("mode");
        if self.mode != mode {
            self.mode = mode.into();
            self.editor.configure(mode, cx);
        }
    }

    pub(crate) fn element(&self) -> Element {
        self.editor.element()
    }
    pub(crate) fn is_focused(&self, cx: &WindowCx) -> bool {
        self.editor.is_focused(cx)
    }
    pub(crate) fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        olo_kit::menu::with_command_profile(self.editor.menus(cx), self.editor.profile())
    }
    pub(crate) fn command(&self, cmd: &str, cx: &mut WindowCx) -> bool {
        self.live.borrow().is_some() && self.editor.command(cmd, cx)
    }
    pub(crate) fn active(&self, active: bool, cx: &mut WindowCx) {
        self.editor.active(active, cx)
    }
    pub(crate) fn shown(&self, shown: bool, cx: &mut WindowCx) {
        self.editor.shown(shown, cx)
    }
    pub(crate) fn state(&self, cx: &WindowCx) -> Value {
        self.editor.state(cx)
    }
    pub(crate) fn prepare_upgrade(&self, cx: &mut WindowCx) {
        self.editor.prepare_upgrade(cx)
    }
    pub(crate) fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.editor.session_blocked(cx)
    }
    pub(crate) fn revision(&self, cx: &WindowCx) -> Option<u64> {
        self.editor.recovery_revision(cx)
    }
    pub(crate) fn close_requested(&self, cx: &mut WindowCx) -> bool {
        self.editor.close_requested(cx)
    }
    pub(crate) fn suspend(&self, cx: &mut WindowCx) {
        self.live.borrow_mut().take();
        self.editor.suspend(cx);
    }
    pub(crate) fn close(&self, cx: &mut WindowCx) {
        self.live.borrow_mut().take();
        self.editor.close(cx);
    }
}
