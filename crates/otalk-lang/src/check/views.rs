//! Type checking for UI elements inside views.

use super::{Checker, Want};
use crate::ast::{Arg, Block, Name, Sort};
use crate::bindings::Control;
use crate::hir::{E, K};
use crate::library::{self, Children};
use crate::problem::{Problem, Span, closest};
use crate::types::Type;

impl Checker<'_> {
    pub(super) fn element(&mut self, id: usize, n: &Name, args: &[Arg], block: Option<&Block>, at: Span) -> E {
        let el = &self.lib.elements[id];
        if self.sort() != Sort::View {
            let help = match self.sort() {
                Sort::Check => "A check looks at the app with functions such as `screen.has(\"…\")`.",
                _ => "Write the function as `view name(…) { … }`.",
            };
            self.problem(Problem::new(at, format!("`{}` is a part of a window, which only a `view` can make.", &**n)).help(help));
            return self.bad(at);
        }
        let needed = el.required();
        let mut out: Vec<(u16, E)> = Vec::new();
        for arg in args {
            let i = match &arg.name {
                Some(name) => match el.arg(name) {
                    Some(i) => i,
                    None => {
                        self.no_argument(id, n, name);
                        if !matches!(arg.value.kind, crate::ast::ExprKind::Lambda(..) | crate::ast::ExprKind::Dot(_)) {
                            self.expr(&arg.value, Want::Any);
                        }
                        continue;
                    }
                },
                // Assign positional arguments to the first unfilled element parameter, even after
                // named ones.
                None => match (0..el.own).find(|i| !out.iter().any(|(o, _)| *o == *i as u16)) {
                    Some(i) => i,
                    None => {
                        self.problem(Problem::new(arg.value.at, format!("`{}` needs a name for this argument.", &**n)).help("For example: `Column(gap: 8, pad: 12) { … }`"));
                        continue;
                    }
                },
            };
            if out.iter().any(|(o, _)| *o == i as u16) {
                self.say(arg.value.at, format!("`{}` is given twice.", el.args[i].name));
                continue;
            }
            let ty = el.args[i].ty.clone();
            let v = self.expr(&arg.value, Want::Is(&ty));
            // Treat an `Option` argument like `border: if on { ... } else { none }` as omitted when
            // `none`.
            let v = match &v.ty {
                Type::Option(_) | Type::Missing if !needed.contains(&&*el.args[i].name) => {
                    let want = Type::option(ty);
                    self.coerce(v, &want)
                }
                _ => self.coerce(v, &ty),
            };
            match (el.args[i].name.as_ref(), &v.k) {
                ("icon", _) => self.icon_name(&v),
                ("provider", K::Text(provider)) if el.control == Control::DocumentModel && library::document_kind(provider).is_none() => {
                    self.say(v.at, "Choose draw, recorder, tables, compare, databases, fontbook or paint for `DocumentModel`.");
                }
                ("resolution", K::Text(size)) if matches!(el.control, Control::RemoteDisplay | Control::DisplayModel) && !library::REMOTE_RESOLUTIONS.contains(&size.as_ref()) => {
                    self.say(v.at, "Choose 1280x800, 1600x900 or 1920x1080 for `RemoteDisplay`.");
                }
                ("position", K::Text(edge)) if el.control == Control::VaultLink && !matches!(edge.as_ref(), "bottom" | "top") => {
                    self.say(v.at, "Choose `bottom` or `top` for `VaultLink`.");
                }
                ("mode", K::Text(mode))
                    if matches!(
                        el.control,
                        Control::VectorCanvas | Control::WaveEditor | Control::SheetEditor | Control::ComparisonView | Control::DatabaseBrowser | Control::FontBrowser | Control::PaintCanvas
                    ) && !library::workspace_mode(&el.name, mode) =>
                {
                    self.say(v.at, format!("Choose a mode for `{}`. {}", el.name, el.doc));
                }
                ("label", K::Text(label)) if el.control == Control::Labeled && label.trim().is_empty() => {
                    self.say(v.at, "Give `Labeled` a visible label.");
                }
                ("context", K::List(labels)) => {
                    if labels.len() > library::MAX_CONTEXT_ITEMS {
                        self.say(v.at, format!("A context menu can have up to {} items.", library::MAX_CONTEXT_ITEMS));
                    } else if let Some(label) = labels.iter().find(|e| matches!(&e.k, K::Text(t) if !library::valid_context_label(t))) {
                        self.say(label.at, format!("Give each menu item a nonblank label of up to {} UTF-8 bytes without control characters.", library::MAX_CONTEXT_LABEL_BYTES));
                    }
                }
                ("drag", K::Text(text)) if !library::valid_drag_text(text) => {
                    self.say(v.at, format!("Use 1 to {} UTF-8 bytes for the text to drag.", library::MAX_DRAG_BYTES));
                }
                _ => {}
            }
            out.push((i as u16, v));
        }
        let given = |name: &str| out.iter().any(|(i, _)| &*el.args[*i as usize].name == name);
        if el.control == Control::DocumentModel {
            // Named arguments can put the mode before its provider.
            let literal = |name: &str| {
                out.iter().find_map(|(i, v)| match &v.k {
                    K::Text(text) if el.args[*i as usize].name.as_ref() == name => Some((v.at, text.as_ref())),
                    _ => None,
                })
            };
            if let (Some((_, provider)), Some((at, mode))) = (literal("provider"), literal("mode"))
                && library::document_kind(provider).is_some()
                && let Err(reason) = library::check_document_mode(provider, mode)
            {
                self.say(at, reason);
            }
        }
        let missing: Vec<&str> = needed.iter().copied().filter(|m| !given(m)).collect();
        if !missing.is_empty() {
            self.say(n.at, format!("`{}` also needs `{}`.", &**n, missing.join("`, `")));
        }
        if given("context") != given("choose") {
            self.say(n.at, "A context menu needs both `context` for its labels and `choose` to handle a selection.");
        }
        if el.name.as_ref() == "Stepper" && given("edit") && given("change") {
            self.say(n.at, "Choose one Stepper handler. Use `edit` while typing or `change` on Enter or when the field loses focus.");
        }
        // Require an accessible `label` on icon-only interactive controls.
        let silent = match &*el.name {
            "Icon" => given("press") || given("context") || given("drag") || given("drop"),
            "Button" | "Check" | "Switch" => !given("label"),
            "Slider" => true,
            "Stepper" | "DatePicker" => !self.cx().labeled,
            "Field" | "Editor" => !given("hint") && !self.cx().labeled,
            _ => false,
        };
        if silent && !given("name") && !given("tip") && !given("hidden") {
            self.problem(Problem::new(n.at, format!("This `{}` has no text, so it needs a name.", &**n)).help(
                "Add `name: \"…\"`, as in `Icon(\"folder\", name: \"Open folder\", press: …)`. Screen readers read it, \
                 and checks find the element by it.",
            ));
        }
        let children = match (el.children, block) {
            (Children::None, None) => None,
            (Children::None, Some(b)) => {
                self.problem(Problem::new(b.at.before(), format!("`{}` can't contain other elements.", &**n)).help("Put them next to it, in a `Row` or a `Column`."));
                None
            }
            (_, None) => Some(Vec::new()),
            (Children::View, Some(b)) => {
                let parent = std::mem::replace(&mut self.cx().labeled, el.control == Control::Labeled);
                let children = self.stmts(b);
                self.cx().labeled = parent;
                Some(children)
            }
        };
        E { ty: Type::View, at, k: K::Element(id as u16, out, children) }
    }

    fn no_argument(&mut self, id: usize, n: &Name, name: &Name) {
        let el = &self.lib.elements[id];
        let mut p = Problem::new(name.at, format!("`{}` has nothing called `{}`.", &**n, &**name));
        let known: Vec<&str> = el.args.iter().map(|a| &*a.name).collect();
        let meant = match &**name {
            "spacing" => Some("gap"),
            "padding" | "inset" => Some("pad"),
            "padding_x" | "horizontal_padding" => Some("pad_x"),
            "padding_y" | "vertical_padding" => Some("pad_y"),
            "background" | "bg" | "background_color" => Some("fill"),
            "on_click" | "on_press" | "on_tap" | "onClick" | "click" | "tap" | "action" => Some("press"),
            "on_change" | "onChange" | "changed" => Some("change"),
            "update" | "on_update" | "onUpdate" if matches!(el.control, Control::DatePicker | Control::ToggleMatrix) => Some("change"),
            "date" if el.control == Control::DatePicker => Some("value"),
            "from" | "min" if el.control == Control::DatePicker => Some("earliest"),
            "to" | "max" if el.control == Control::DatePicker => Some("latest"),
            "cells" if el.control == Control::ToggleMatrix => Some("values"),
            "on_submit" | "submit" | "on_enter" => Some("enter"),
            "placeholder" => Some("hint"),
            "font_size" | "text_size" => Some("size"),
            "bold" | "font_weight" => Some("weight"),
            "foreground" | "text_color" | "fg" => Some("color"),
            "tooltip" | "title" => Some("tip"),
            "label" | "aria_label" | "accessibility_label" => Some("name"),
            "max_lines" | "line_limit" => Some("lines"),
            "flex" | "weight" => Some("grow"),
            "multiline" => Some("many_lines"),
            "autofocus" | "focused" => Some("focus"),
            w => closest(w, known.iter().copied()),
        }
        .filter(|m| known.contains(m));
        p = match meant {
            Some(m) => p.fix(format!("did you mean `{m}`"), name.at, m),
            None => {
                let own: Vec<&str> = el.args[..el.own].iter().map(|a| &*a.name).collect();
                let own = if own.is_empty() { String::new() } else { format!("Its own are {}. ", own.join(", ")) };
                p.help(format!("{own}See the `views` topic for what every element takes."))
            }
        };
        self.problem(p);
    }

    /// Validates literal Olo icon names at compile time.
    pub(super) fn icon_name(&mut self, v: &E) {
        if let K::Text(name) = &v.k {
            let known = crate::icon_names();
            if !name.is_empty() && !known.is_empty() && known.binary_search(&&**name).is_err() {
                let mut p = Problem::new(v.at, format!("This icon set has no \"{name}\" icon."));
                if let Some(m) = closest(name, known.iter().copied()) {
                    p = p.fix(format!("did you mean \"{m}\""), v.at, format!("\"{m}\""));
                } else {
                    p = p.help(format!("Use a name from this set, such as \"{}\".", known[0]));
                }
                self.problem(p);
            }
        }
    }
}
