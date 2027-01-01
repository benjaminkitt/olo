//! The native elements for a checked view. The VM only supplies rows
//! for the visible range. Olo handles pointer feedback and scrolling.

mod art;
mod colors;
mod components;
mod date_picker;
mod form;
mod game;
pub(crate) mod keypad;
mod layout;
pub(crate) mod lists;
pub(crate) mod platform;
mod readings;
mod stepper;
pub(crate) mod toggle_matrix;
mod workspace;
use layout::Flow;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use olo_kit::{
    ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, Styled as _, canvas, div, icons, metrics as m, point, px, relative, style,
    theme, tip,
    widgets::{Button, CheckBox, ScrollView, Slider, StringView, separator},
};
use otalk_lang::bindings::Control;
use otalk_runtime::{Node, View};
use serde_json::Value;

use crate::{
    bridge::{Snapshot, Window, gestures},
    inputs::Inputs,
    table,
};

pub(crate) trait Props {
    fn string(&self, name: &str) -> &str;
    fn flag(&self, name: &str) -> bool;
    fn number(&self, name: &str) -> Option<f32>;
    fn usize(&self, name: &str) -> usize;
    fn font_size(&self) -> f32;
    fn color(&self, name: &str) -> Option<olo_kit::Hsla>;
}

impl Props for Node {
    fn string(&self, name: &str) -> &str {
        self.props.get(name).and_then(Value::as_str).unwrap_or_default()
    }
    fn flag(&self, name: &str) -> bool {
        self.props.get(name).and_then(Value::as_bool).unwrap_or(false)
    }
    fn number(&self, name: &str) -> Option<f32> {
        self.props.get(name).and_then(Value::as_f64).map(|n| n.clamp(0.0, 1_000_000.0) as f32)
    }
    fn usize(&self, name: &str) -> usize {
        self.props.get(name).and_then(Value::as_u64).unwrap_or_default() as usize
    }
    fn font_size(&self) -> f32 {
        layout::font_size(self)
    }
    fn color(&self, name: &str) -> Option<olo_kit::Hsla> {
        let hex = self.string(name).strip_prefix('#')?;
        let value = u32::from_str_radix(hex, 16).ok()?;
        let rgba = match hex.len() {
            6 => value << 8 | 255,
            8 => value,
            _ => return None,
        };
        Some(style::c(rgba.to_be_bytes()))
    }
}

#[derive(Default)]
pub(crate) struct Controls {
    pub(crate) app_icon: std::sync::Arc<str>,
    pub(crate) platform: platform::Platform,
    pub(crate) previews: std::sync::Arc<HashMap<String, std::sync::Arc<olo_kit::RenderImage>>>,
    pub(crate) inputs: Inputs,
    scroll: HashMap<String, Scroller>,
    matrices: HashMap<String, toggle_matrix::Binding>,
    color_pick: colors::Selection,
    rooms: HashMap<String, layout::Room>,
    month: date_picker::Layout,
}

#[derive(Clone, Copy)]
enum ListPosition {
    Row(usize),
    Saved(f32),
}

struct Scroller {
    handle: ScrollHandle,
    pending: std::cell::Cell<Option<ListPosition>>,
    compact_pitch: std::cell::Cell<f32>,
    form: Option<Box<form::Form>>,
    list: Option<Box<lists::Navigation>>,
    cursor: readings::Cursor,
    selection: table::Selection,
    bring: Option<usize>,
    across: Option<usize>,
    query: Option<usize>,
    visible: Option<(Range<usize>, Range<usize>)>,
}

fn virtualized(node: &Node) -> bool {
    matches!(node.kind.as_str(), "Rows" | "Table" | "DataTable")
}

fn scrolls(node: &Node) -> bool {
    matches!(node.kind.as_str(), "ItemList" | "Breakdown") || virtualized(node) || node.flag("scroll") || node.flag("scroll_x")
}

impl Controls {
    pub(crate) fn selecting(&self) -> bool {
        self.color_pick.dragging() || self.scroll.values().any(|s| s.selection.dragging())
    }

    pub(crate) fn end_selection(&self) {
        self.color_pick.cancel();
        for binding in self.matrices.values() {
            binding.grid.cancel_press();
        }
        for scroller in self.scroll.values() {
            scroller.selection.release();
        }
    }

    pub(crate) fn sync(&mut self, view: &View, owner: &std::sync::Arc<()>, saved: Option<&Snapshot>, serial: u64, cx: &mut Cx<Window>) {
        self.inputs.update(view, saved, serial, cx);
        self.color_pick.sync(view, owner);
        self.month.single = self.inputs.single_date(view);
        if !self.rooms.is_empty() || !self.month.is_empty() {
            let live: HashSet<_> = view.walk().map(|n| n.key.as_str()).collect();
            self.rooms.retain(|key, _| live.contains(key.as_str()));
            self.month.retain(&live);
        }
        let scrolling = || view.walk().filter_map(|n| if scrolls(n) || n.kind == "ToggleMatrix" { Some(n) } else { layout::preview_form(n).or_else(|| n.native_inspector()) });
        let present: HashSet<_> = scrolling().map(|n| (n.key.as_str(), n.kind == "ToggleMatrix")).collect();
        self.scroll.retain(|key, _| present.contains(&(key.as_str(), false)));
        self.matrices.retain(|key, _| present.contains(&(key.as_str(), true)));
        for node in scrolling() {
            if node.kind == "ToggleMatrix" {
                self.matrices.entry(node.key.clone()).or_default().sync(node, owner);
                continue;
            }
            let scroll = self.scroll.entry(node.key.clone()).or_insert_with(|| Scroller {
                handle: ScrollHandle::new(),
                pending: Default::default(),
                compact_pitch: Default::default(),
                form: None,
                list: None,
                cursor: Default::default(),
                selection: Default::default(),
                bring: None,
                across: None,
                query: None,
                visible: None,
            });
            if layout::control_form(node) {
                scroll.form.get_or_insert_with(Default::default).sync(node);
            } else if scroll.form.take().is_some() || node.kind != "ItemList" {
                scroll.handle.wheel_row_pitch(0);
            }
            if !node.callbacks.contains_key("pick") || node.usize("rows") == 0 || node.usize("columns") == 0 {
                scroll.selection.release();
            }
            let index = |key: &str| node.props.get(key).and_then(Value::as_u64).map(|v| v as usize);
            let bring = index("bring").or_else(|| index("bring_row"));
            let across = index("bring_column");
            let query = index("query_revision");
            let saved_offset = saved.and_then(|state| state.scroll.get(&node.key));
            let measured = node.kind == "ItemList" || scroll.form.is_some();
            if saved.is_some() || !measured {
                scroll.pending.set(saved_offset.filter(|_| measured).map(|&(_, y)| ListPosition::Saved(y)));
            }
            if node.kind == "Rows" || (node.kind == "ItemList" && (scroll.list.is_some() || lists::actionable(node))) {
                let nav = scroll.list.get_or_insert_with(Default::default);
                let reveal = nav.sync(node, owner, bring, serial, cx);
                if nav.enabled() {
                    if let Some(&(x, y)) = saved_offset {
                        scroll.handle.set_offset_once_laid_out(cx, point(px(x), px(y)));
                        nav.cancel();
                    } else if let Some(index) = reveal {
                        if node.kind == "ItemList" {
                            scroll.pending.set(Some(ListPosition::Row(index)));
                        } else {
                            nav.reveal(&scroll.handle, index, true, cx);
                        }
                    }
                    scroll.bring = if node.kind == "ItemList" { layout::selected_item(node) } else { bring };
                    continue;
                }
            } else {
                scroll.list = None;
            }
            if matches!(node.kind.as_str(), "ItemList" | "Breakdown") {
                let selected = if node.kind == "ItemList" {
                    layout::selected_item(node)
                } else if node.props.contains_key("sum") {
                    index("bring_row")
                } else {
                    index("selected")
                };
                let mut reveal = selected.filter(|_| selected != scroll.bring);
                if node.kind == "Breakdown" {
                    reveal = scroll.cursor.sync(node, reveal, cx);
                }
                if let Some(&(x, y)) = saved_offset {
                    scroll.handle.set_offset_once_laid_out(cx, point(px(x), px(y)));
                } else if let Some(row) = reveal {
                    if node.kind == "ItemList" {
                        scroll.pending.set(Some(ListPosition::Row(row)));
                    } else {
                        scroll.handle.scroll_to_item(cx, row);
                    }
                }
                scroll.bring = selected;
                continue;
            }
            if let Some(&(x, y)) = saved_offset {
                scroll.handle.set_offset_once_laid_out(cx, point(px(x), px(y)));
            } else {
                table::reveal(node, &scroll.handle, bring.filter(|_| bring != scroll.bring || query != scroll.query), across.filter(|_| across != scroll.across), cx);
            }
            scroll.bring = bring;
            scroll.across = across;
            scroll.query = query;
        }
    }

    pub(crate) fn offsets(&self) -> HashMap<String, (f32, f32)> {
        self.scroll
            .iter()
            .map(|(key, scroll)| {
                let p = scroll.handle.offset();
                (key.clone(), (f32::from(p.x), f32::from(p.y)))
            })
            .collect()
    }

    pub(crate) fn set_visible(&mut self, key: &str, rows: &Range<usize>, cols: &Range<usize>) -> bool {
        let Some(scroll) = self.scroll.get_mut(key) else { return false };
        if scroll.visible.as_ref().is_some_and(|(r, c)| r == rows && c == cols) {
            return false;
        }
        scroll.visible = Some((rows.clone(), cols.clone()));
        true
    }

    pub(crate) fn resized(&mut self) {
        // A list or toolbar can keep its bounds while its neighbours
        // change size. Layout reports only the bounds that changed.
        self.rooms.retain(|_, room| room.height.is_some());
    }

    pub(crate) fn draw(&self, view: &View, gestures: &gestures::Gestures, viewport: (f32, f32), fitting_alert: bool, cx: &mut Cx<Window>) -> Element {
        // A status row can appear before the app during an update. Keep
        // the controls attached so a second press still hits the same
        // native button under Olo's double-click guard.
        let mut root = div().id("otalk-content").flex().flex_col().min_w_0();
        let nodes = view.nodes.iter().filter(|n| !matches!(n.kind.as_str(), "Title" | "WindowStyle" | "Commands"));
        // Measure fixed rows at their natural height, even inside a lone
        // Panel. A list or editor fills its pane and needs room to shrink.
        let measure =
            fitting_alert && !nodes.clone().any(|n| !n.flag("away") && (layout::fill_stack(n, false) || scrolls(n) || n.number("grow").is_some_and(|v| v > 0.) || n.number("fill_height").is_some()));
        let flow = Flow::root(viewport, !measure && nodes.clone().nth(1).is_none());
        root = if measure { root.flex_shrink_0() } else { root.flex_1().min_h_0() };
        if fitting_alert {
            root = root.on_layout_bounds_changed(move |b, cx| {
                // Use the unscrolled position so scrolling cannot change the range.
                let bottom = if measure { b.bottom() } else { b.top() + px(Self::SHALLOW_HEIGHT) };
                olo_kit::set_content_height(cx, Some(f32::from(bottom)));
            });
        }
        for node in nodes {
            let item = self.element(node, false, false, gestures, flow, cx);
            root = root.child(if layout::fill_stack(node, false) { item.flex_grow() } else { item });
        }
        root
    }

    fn element(&self, n: &Node, row: bool, selected: bool, gestures: &gestures::Gestures, flow: Flow<'_>, cx: &mut Cx<Window>) -> Element {
        // A checked view can nest 64 controls. Without optimization the
        // element and group frames together use over 400 KiB per level.
        // Check before either frame, including for plain rows and columns.
        stacker::maybe_grow(1024 * 1024, 4 * 1024 * 1024, || self.render_element(n, row, selected, gestures, flow, cx))
    }

    fn render_element(&self, n: &Node, row: bool, selected: bool, gestures: &gestures::Gestures, flow: Flow<'_>, cx: &mut Cx<Window>) -> Element {
        let key = n.key.clone();
        // Inputs retains hidden editors and their undo history. An editor
        // drawn with zero width would paint its hint over the visible tab.
        if n.flag("away") {
            return div().id(key).hidden();
        }
        let changes = n.callbacks.contains_key("change");
        let presses = n.callbacks.contains_key("press");
        let twice = n.callbacks.contains_key("double_press");
        let selected = selected || n.flag("selected");
        let name = n.string("name");
        let kind = n.kind.as_str();
        let Some(control) = Control::lookup(kind) else {
            return StringView::new(format!("Unknown control “{kind}”")).cut(true).into_element();
        };
        let mut flow = flow;
        flow.action_row |= (presses || twice) && matches!(kind, "Row" | "ListItem");
        let mut element = match control {
            Control::Playfield => game::playfield(n),
            Control::Commands
            | Control::Sprite
            | Control::Navigator
            | Control::NavigationItem
            | Control::NavigationAction
            | Control::HostTree
            | Control::ActivityList
            | Control::PaneContent
            | Control::WorkspaceArea
            | Control::TabStrip
            | Control::Breadcrumbs
            | Control::FindBar
            | Control::PaneGrid
            | Control::StatusLine
            | Control::StatusItem
            | Control::AppMenu
            | Control::CommandItem
            | Control::CommandList
            | Control::KeyBindings
            | Control::KeyBinding
            | Control::CommandBrowser
            | Control::CommandPage
            | Control::CommandCategory
            | Control::CommandTool
            | Control::ReportBook
            | Control::ReportPage
            | Control::ReportValue
            | Control::PreferenceBook
            | Control::PreferenceSection
            | Control::PreferenceItem => return div().hidden(),
            Control::VolumePicker
            | Control::UsageMap
            | Control::FolderView
            | Control::ActivityBrowser
            | Control::RemoteDisplay
            | Control::VectorCanvas
            | Control::WaveEditor
            | Control::SheetEditor
            | Control::ComparisonView
            | Control::DatabaseBrowser
            | Control::FontBrowser
            | Control::PaintCanvas
            | Control::DocumentModel
            | Control::TerminalLayout
            | Control::CapturePreview
            | Control::CaptureDestination
            | Control::CaptureActions
            | Control::CaptureCaption
            | Control::CopyScreenshot
            | Control::ScreenRecording
            | Control::TakeScreenshot
            | Control::SaveScreenshot
            | Control::UsageModel
            | Control::FolderModel
            | Control::DisplayModel
            | Control::VaultModel
            | Control::MonitorModel => self.platform.element(n, flow, cx),
            Control::RexHostTool | Control::RexSessionTool | Control::RexSetupTool => self.platform.rex_tool(n, cx),
            Control::UsagePath
            | Control::UsageSplit
            | Control::UsageRings
            | Control::UsageList
            | Control::UsageStatus
            | Control::UsageDetails
            | Control::UsageGuide
            | Control::UsageCollector
            | Control::RexVault
            | Control::VaultNavigation
            | Control::VaultTools
            | Control::VaultLink
            | Control::VaultAction
            | Control::VaultSearch
            | Control::VaultEntries
            | Control::VaultStatus
            | Control::PasswordPicker
            | Control::VaultScope
            | Control::VaultLifetime
            | Control::RexSessionColor
            | Control::PaneHeaderAction
            | Control::MinimizedPaneAction
            | Control::FolderNavigator
            | Control::FolderBack
            | Control::FolderForward
            | Control::FolderUp
            | Control::FolderHome
            | Control::FolderLocation
            | Control::FolderRefresh
            | Control::FolderQuickLook
            | Control::FolderInfo
            | Control::FolderItems
            | Control::FolderStatus
            | Control::FolderCount
            | Control::FolderFreeSpace
            | Control::DisplayLogin
            | Control::RemoteBadge
            | Control::RemoteGuidance
            | Control::ComputerField
            | Control::AccountField
            | Control::RemotePassword
            | Control::SavedLogin
            | Control::ConnectionIssue
            | Control::ConnectButton
            | Control::RemoteScreen
            | Control::DisplayBar
            | Control::ConnectedComputer
            | Control::RemoteDimensions
            | Control::SecureAttention
            | Control::DisconnectButton
            | Control::MonitorNavigation
            | Control::ReadingGrid
            | Control::ResourceTile
            | Control::ResourceGraph
            | Control::ResourceValue
            | Control::BusyProcesses
            | Control::ProcessTools
            | Control::ProcessSearch
            | Control::ProcessFilters
            | Control::ProcessTree
            | Control::ProcessList
            | Control::ProcessStatus
            | Control::ProcessActions
            | Control::InspectProcess
            | Control::QuitProcess
            | Control::ForceQuitProcess
            | Control::ProcessorUse
            | Control::ProcessorCores
            | Control::ProcessorSpeeds
            | Control::IdleStates
            | Control::SystemLoad
            | Control::MemoryUse
            | Control::CompressedSwap
            | Control::MemoryPressure
            | Control::MemoryCounters
            | Control::DriveActivity
            | Control::VolumeSpace
            | Control::StoragePressure
            | Control::NetworkLinks
            | Control::NetworkPrograms
            | Control::NetworkConnections
            | Control::GraphicsLoad
            | Control::GraphicsReadings
            | Control::GraphicsPrograms
            | Control::DisplayFrames
            | Control::FrameCapture
            | Control::PointerReports
            | Control::TouchpadReports
            | Control::InputCounts
            | Control::CommandSuggestions
            | Control::SuggestionLatency
            | Control::SuggestionTraining
            | Control::BatteryLevel
            | Control::FanSpeeds
            | Control::SensorReadings
            | Control::ComputerInfo
            | Control::ResourcePressure
            | Control::KernelSettings
            | Control::SupervisorStatus
            | Control::SupervisorFindings
            | Control::BackgroundJobs
            | Control::GraphCollection => return div().hidden(),
            Control::ThemeTool => self.platform.theme_tool(n, cx),
            Control::ColorPicker => colors::draw(n, flow, &self.color_pick, cx),
            Control::TerminalTool => self.platform.terminal_tool(n, cx),
            Control::Readout => keypad::readout(n, &self.inputs, cx),
            Control::Button if flow.keypad => keypad::key(n, cx, &self.inputs, flow.math_keypad),
            Control::Help => StringView::new(n.string("content").to_owned()).small(true).dim(true).lines(4).into_element(),
            Control::DatePicker => date_picker::draw(n, &self.inputs, self.month.inline(n, flow.month_space), flow.problem, cx),
            Control::Problem => olo_kit::widgets::inline_error(n.string("content").to_owned()),
            Control::Preview => readings::preview(n, self.previews.get(&key).cloned()),
            Control::Trend => readings::trend(n, flow.short()),
            Control::Breakdown => readings::breakdown(n, &self.scroll[&key], flow.width, flow.shallow(), cx).relative().child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0()),
            Control::Stepper => stepper::draw(n, &self.inputs, cx),
            Control::ToggleMatrix => toggle_matrix::draw(n, &self.matrices[&key], row, cx),
            Control::Keypad
            | Control::Workspace
            | Control::Confirmation
            | Control::Progress
            | Control::Metric
            | Control::Property
            | Control::Dashboard
            | Control::Pane
            | Control::Panel
            | Control::Section
            | Control::Form
            | Control::Labeled
            | Control::FieldRow
            | Control::Toolbar
            | Control::ActionBar
            | Control::TabBar
            | Control::Split
            | Control::ItemList
            | Control::ListItem
            | Control::EmptyState => self.group(n, flow, selected, gestures, cx),
            Control::Row | Control::Column | Control::Rich => {
                let horizontal = kind == "Row";
                let share = kind != "Rich" && !scrolls(n);
                let child_flow = flow.stack(n);
                let children = n.children.iter().filter(|c| !matches!(c.kind.as_str(), "Title" | "WindowStyle")).map(|child| {
                    let item = self.element(child, horizontal, selected, gestures, child_flow, cx);
                    // Virtual rows are positioned absolutely, so their list
                    // and any section around it have no intrinsic width.
                    if share && layout::fill_stack(child, horizontal) { item.flex_grow() } else { item }
                });
                let stack = stack(n).children(children);
                if scrolls(n) {
                    let content = if n.number("pad").is_none() { stack.p(px(m::TIGHT)) } else { stack };
                    ScrollView::new(&self.scroll[&key].handle)
                        .horizontal(n.flag("scroll_x"))
                        .vertical(n.flag("scroll"))
                        .background(theme::palette().list_background)
                        .child(content.flex_shrink_0())
                        .into_element()
                } else if layout::fill_stack(n, row) {
                    stack.flex_1().min_h_0().min_w_0()
                } else {
                    stack
                }
            }
            Control::Rows | Control::Table | Control::DataTable => {
                let scroll = &self.scroll[&key];
                let list = scroll.navigation().map(|nav| (nav, gestures));
                let mut row = flow.unstyled();
                row.list_row = list.is_some();
                table::list(n, &scroll.handle, &scroll.selection, list, flow.width, cx, |cell, cx| {
                    let element = self.element(cell, true, false, gestures, row, cx);
                    if let Some(nav) = scroll.list.as_deref() {
                        return nav.track_item(element, n, cell, cx);
                    }
                    element
                })
            }
            Control::Text | Control::Span => {
                let label = text(n, row, selected, flow);
                if !row
                    && !flow.center
                    && let Some(icon) = art::subject(n.string("subject"))
                {
                    if flow.solo {
                        let line = style::line_row(label_size(n, flow));
                        let mut figure = div().flex().flex_col().items_center().min_h(px(line));
                        if flow.show_illustration() {
                            // Let the picture give way first when an action
                            // wraps or another button needs its own line.
                            let side = if flow.short() { 48. } else { 64. };
                            let picture = canvas(move |g, b| {
                                let room = f32::from(b.size.width).min(f32::from(b.size.height) - m::SPACING);
                                if let Some(size) = [64., 48., 32., m::CONTROL_HEIGHT].into_iter().find(|&size| size <= room) {
                                    let center = point(b.center().x, b.center().y - px(m::SPACING / 2.));
                                    icons::paint(g, style::snap_centred(g, center, size, size), icon);
                                }
                            })
                            .paint_key(style::key(("figure", icon)))
                            .w(px(side))
                            .h(px(side + m::SPACING))
                            .min_h_0();
                            figure = figure.child(picture);
                        }
                        figure.child(label.w_full().flex_shrink_0())
                    } else {
                        let size = if flow.short() {
                            20.
                        } else if flow.headline {
                            40.
                        } else {
                            32.
                        };
                        let font = label_size(n, flow);
                        if layout::fits_subject(n, flow.width, size, font) {
                            let icon = art::beside_text(icon, size, font, m::CONTROL_HEIGHT.max(style::line_row(font)));
                            div().flex().min_w_0().items_center().gap(px(m::SPACING)).child(icon).child(label.flex_1().min_w_0())
                        } else {
                            label
                        }
                    }
                } else {
                    label
                }
            }
            Control::Space => div().flex_1(),
            Control::Line => separator().into_element(),
            Control::Icon => {
                let icon = n.string("icon");
                let size = n.number("size").unwrap_or(if flow.center { 48. } else { 16. }).clamp(12.0, 128.0);
                // App source can name a native icon, never an arbitrary file.
                if icon.contains('/') || icon.contains("..") {
                    return div();
                }
                let icon = icon.to_owned();
                let paint = style::key((&icon, size.to_bits()));
                canvas(move |g, b| {
                    icons::paint(g, b, &icon);
                })
                .paint_key(paint)
                .size(px(size))
                .flex_shrink_0()
            }
            Control::Button => {
                let full = if n.string("label").is_empty() { n.label() } else { n.string("label") };
                let label = if flow.shorten { components::short_label(n) } else { full };
                let main = n.string("kind") == "main";
                let mut button = Button::new(label.to_owned()).id(key.clone()).enabled(presses || twice || gestures::enabled(n)).default(main);
                if n.props.contains_key("selected") {
                    button = if flow.document { button.document_tab(n.flag("selected")) } else { button.pushed(n.flag("selected")) };
                }
                if flow.small_button {
                    button = button.small().height(m::CONTROL_HEIGHT);
                }
                if let Some(min) = flow.button_min {
                    button = button.min_width(min);
                }
                if let Some(width) = n.number("max_width").or(flow.limit) {
                    button = button.max_width(width);
                }
                if !n.string("tip").is_empty() {
                    button = button.tip(n.string("tip").to_owned());
                } else if full != label {
                    button = button.tip(full.to_owned());
                }
                let target = key.clone();
                if presses || twice {
                    button = button.on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
                        if !e.standard_click() {
                            return;
                        }
                        cx.stop_propagation();
                        let action = if twice && (e.click_count() == 2 || (!presses && e.is_keyboard())) {
                            "double_press"
                        } else if presses {
                            "press"
                        } else {
                            return;
                        };
                        if main && matches!(e, ClickEvent::Keyboard(k) if k.button == olo_kit::KeyboardButton::Enter) {
                            if let Some(button) = w.component_node(&target) {
                                let guard = gestures::Guard::DefaultButton(Box::new(button.clone()));
                                w.invoke_guarded(&target, action, vec![], guard, cx);
                            }
                        } else {
                            w.invoke(&target, action, vec![], cx);
                        }
                    }));
                }
                button.into_element()
            }
            Control::Check | Control::Switch => {
                let target = key.clone();
                let mark = CheckBox::new(n.string("label").to_owned(), n.flag("on")).id(key.clone()).height(flow.line_height.unwrap_or(m::CONTROL_HEIGHT)).enabled(changes).on_toggle(cx.listener(
                    move |w: &mut Window, checked: &bool, cx| {
                        cx.stop_propagation();
                        w.invoke(&target, "change", vec![(*checked).into()], cx);
                    },
                ));
                if flow.flexible { mark.wrap().into_element() } else { mark.into_element() }
            }
            Control::Choices => components::choices(n, flow, cx),
            Control::CommandMenu => components::menu(n, flow.width, cx),
            Control::Slider => {
                let target = key.clone();
                // These are signed values, independent of the layout
                // limits. Leave room for Slider to subtract the endpoints.
                let parameter = |key: &str| n.props.get(key)?.as_f64().map(|v| (v as f32).clamp(f32::MIN / 2., f32::MAX / 2.));
                let from = parameter("from").unwrap_or(0.);
                let to = parameter("to").unwrap_or(1.).max(from);
                let mut slider = Slider::new(key.clone(), parameter("value").unwrap_or(from), from..=to).enabled(changes);
                slider = if flow.meter { slider.name(name.to_owned()) } else { slider.label(name.to_owned()) };
                if let Some(step) = parameter("step").filter(|s| *s > 0.) {
                    slider = slider.step(step);
                }
                slider.on_change(cx.listener(move |w: &mut Window, value: &f32, cx| w.invoke(&target, "change", vec![(*value).into()], cx))).into_element()
            }
            Control::Bar => readings::bar(n, flow.meter),
            Control::DayTrack => readings::day_track(n, row || flow.shallow()),
            Control::Field if layout::search_field(n) => {
                let target = key.clone();
                let clear = Button::new("Clear").id(format!("{key}/clear-search")).enabled(changes && !n.string("text").is_empty()).on_click(cx.listener(move |w: &mut Window, _: &ClickEvent, cx| {
                    if w.component_node(&target).is_some_and(|n| n.kind == "Field" && n.flag("search") && n.callbacks.contains_key("change")) {
                        w.controls.inputs.clear_search(&target, cx);
                    }
                }));
                div().flex().items_center().gap(px(flow.command_gap.unwrap_or(m::SPACING))).min_w_0().child(self.inputs.draw(n, flow.problem, cx).flex_1().min_w_0()).child(clear)
            }
            Control::Field | Control::Editor => self.inputs.draw(n, flow.problem, cx),
            Control::Title | Control::WindowStyle => return div().hidden(),
            // Parts have no independent authority. Only a validated
            // DocumentModel sends their description to its native view.
            Control::ToolStrip
            | Control::ToolButton
            | Control::VectorPickers
            | Control::VectorStroke
            | Control::VectorWidth
            | Control::VectorFill
            | Control::VectorZoom
            | Control::VectorDesk
            | Control::VectorPage
            | Control::VectorPalette
            | Control::VectorTool
            | Control::VectorInspector
            | Control::VectorPanel
            | Control::VectorGeometry
            | Control::VectorColors
            | Control::VectorEffects
            | Control::VectorType
            | Control::VectorLayers
            | Control::VectorLayerOrder
            | Control::VectorObjects
            | Control::ArtboardSize
            | Control::ArtboardOrder
            | Control::ArtboardGuides
            | Control::VectorHistory
            | Control::VectorSymbols
            | Control::VectorTemplate
            | Control::VectorStatus
            | Control::ArtboardPicker
            | Control::VectorFileStatus
            | Control::VectorDimensions
            | Control::AudioWorkspace
            | Control::AudioInspector
            | Control::TrackTimeline
            | Control::RecordingStatus
            | Control::AudioNotice
            | Control::AudioZoom
            | Control::AudioTransport
            | Control::RecordButton
            | Control::PlaybackButton
            | Control::StopButton
            | Control::PauseRecording
            | Control::RepeatPlayback
            | Control::PlaybackSpeed
            | Control::RecordingLevels
            | Control::AudioButton
            | Control::RecordingSource
            | Control::StereoInput
            | Control::InputGain
            | Control::HeadphoneMonitor
            | Control::TrackSelector
            | Control::TrackName
            | Control::TrackMute
            | Control::TrackSolo
            | Control::ChannelRouting
            | Control::TrackVolume
            | Control::StereoPan
            | Control::MasterVolume
            | Control::SelectionGain
            | Control::EqualizerBand
            | Control::CompressorThreshold
            | Control::CompressorRatio
            | Control::NoiseFloor
            | Control::SilenceDuration
            | Control::FramePosition
            | Control::MarkerName
            | Control::MarkerList
            | Control::TranscriptList
            | Control::TranscriptDetail
            | Control::RecordingMetadata
            | Control::RecordingFolder
            | Control::RecordingSearch
            | Control::RecordingList
            | Control::AudioHistory
            | Control::SheetGrid
            | Control::CellAddress
            | Control::FormulaBar
            | Control::FormulaAction
            | Control::SheetTabs
            | Control::WorkbookTitle
            | Control::SelectionSummary
            | Control::FormulaHints
            | Control::SheetProgress
            | Control::SheetSplit
            | Control::SheetInspector
            | Control::CellTypography
            | Control::CellColors
            | Control::NumberFormats
            | Control::SheetSettings
            | Control::RangeNames
            | Control::CellDimensions
            | Control::SortRows
            | Control::RowFilter
            | Control::CellValidation
            | Control::FindCells
            | Control::PivotFields
            | Control::ChartPreview
            | Control::ChartSettings
            | Control::PrintArea
            | Control::PrintHeaders
            | Control::SheetHistory
            | Control::SheetCommand
            | Control::ComparisonArea
            | Control::ComparisonSource
            | Control::SwapSources
            | Control::FolderReturn
            | Control::DiffLines
            | Control::DiffEditor
            | Control::MergeProgress
            | Control::MergeChoice
            | Control::SaveMergeResult
            | Control::FolderEntries
            | Control::ComparedImage
            | Control::ComparisonStatus
            | Control::ChangeNavigation
            | Control::FolderDifferenceFilter
            | Control::InspectEntry
            | Control::ImageMix
            | Control::ImageZoom
            | Control::ComparisonInspector
            | Control::ComparisonOptions
            | Control::ComparisonSetting
            | Control::ComparisonPattern
            | Control::ApplyPatterns
            | Control::FolderCopyPreview
            | Control::ComparisonHistory
            | Control::GitRevisions
            | Control::GitFile
            | Control::GitRevision
            | Control::GitCompare
            | Control::GitMergeBase
            | Control::ImageThreshold
            | Control::ImageRegions
            | Control::PixelInspector
            | Control::DatabaseStart
            | Control::ConnectionPicker
            | Control::DatabaseSplit
            | Control::TableNavigator
            | Control::TableFilter
            | Control::DataGrid
            | Control::RowActions
            | Control::PageNavigation
            | Control::SchemaDefinition
            | Control::SqlTabs
            | Control::SqlEditor
            | Control::SqlActions
            | Control::SqlMessages
            | Control::ResultTabs
            | Control::TransactionBar
            | Control::TransactionReview
            | Control::OperationList
            | Control::ChangePreview
            | Control::TransactionActions
            | Control::RelationshipInspector
            | Control::RelationshipMap
            | Control::RelationshipList
            | Control::RelationshipActions
            | Control::FontSplit
            | Control::FontPanel
            | Control::FontScope
            | Control::FontSearch
            | Control::FontList
            | Control::VariationAxes
            | Control::OpenTypeFeatures
            | Control::FontFavorite
            | Control::FontCollections
            | Control::PinnedFaces
            | Control::FontHistory
            | Control::FontClassFilter
            | Control::FontWeightFilter
            | Control::FontLanguageFilter
            | Control::FontGroupFilter
            | Control::FontFacePicker
            | Control::SpecimenRole
            | Control::SpecimenEditor
            | Control::SpecimenSize
            | Control::FontProofActions
            | Control::GlyphSearch
            | Control::FontFileName
            | Control::FontProof
            | Control::FontStatus
            | Control::FontManagement
            | Control::BitmapDesk
            | Control::BitmapSurface
            | Control::BitmapToolbox
            | Control::BitmapTool
            | Control::BitmapInspector
            | Control::BitmapPanel
            | Control::BitmapSwatches
            | Control::LayerHeading
            | Control::LayerList
            | Control::LayerBlend
            | Control::LayerOpacity
            | Control::LayerVisibility
            | Control::LayerAlpha
            | Control::LayerMask
            | Control::LayerOrder
            | Control::LayerText
            | Control::BrushHardness
            | Control::BrushSpacing
            | Control::BrushOpacity
            | Control::BrushSmoothing
            | Control::BrushPressure
            | Control::ColorTolerance
            | Control::CloneSource
            | Control::BitmapInks
            | Control::HueWheel
            | Control::InkChannel
            | Control::InkPalette
            | Control::RecentInks
            | Control::InkRamps
            | Control::BitmapFilter
            | Control::FilterCurve
            | Control::FilterSettings
            | Control::ApplyFilter
            | Control::BitmapHistory
            | Control::BitmapNavigator
            | Control::BitmapStatus
            | Control::BitmapTitle
            | Control::BitmapDimensions
            | Control::BitmapZoom
            | Control::BitmapInkMenu
            | Control::BitmapAction => return div().hidden(),
        };
        // A callback can replace a slider with an icon under the same
        // source key before mouse-up. Retire the slider's held state.
        element = dimensions(element, n).id(olo_kit::ElementId::named_usize(key.clone(), control as usize));
        if flow.action_row && (matches!(control, Control::DatePicker | Control::ToggleMatrix) || control == Control::ColorPicker && n.flag("plane")) {
            // A press and its release must both belong to this control,
            // or both to its row. A drag across the boundary does neither.
            element = element.occlude();
        }
        if flow.pane_end {
            let tail = key.clone();
            element = element.on_bounds_changed(cx.listener(move |w: &mut Window, b, cx| w.controls.month.measured(&tail, b, false, cx)));
        }
        if n.flag("hidden") {
            element = element.agent_hidden();
        }
        if platform::component(n) || matches!(kind, "Readout" | "Playfield") {
            return element;
        }
        if kind == "ListItem" {
            element = lists::row_contents(n, element);
        }
        if flow.list_row && (kind == "ListItem" || lists::heading(n)) {
            // The full-width row owns the label, pointer and keyboard handlers.
            return element;
        }
        element = describe(element, n);
        if matches!(kind, "ItemList" | "Rows")
            && let Some(list) = self.scroll[&key].list.as_deref()
        {
            element = list.attach(element, n, &self.scroll[&key].handle, cx);
        }
        if kind == "ListItem" && n.flag("inactive_row") {
            if selected {
                element = element.bg(style::c(theme::palette().list_selected_background));
            }
            return element;
        }
        let hint = n.string("tip");
        // The kit already offers the full text when a label is clipped.
        if kind != "Button" && !hint.is_empty() && !(kind == "Text" && hint == n.string("content")) {
            element = if kind == "ListItem" { tip::on_row(element, key.clone(), hint.to_owned()) } else { tip::on(element, key.clone(), hint.to_owned()) };
        }
        if !matches!(kind, "Button" | "CommandMenu") && (presses || twice) {
            let list_item = kind == "ListItem";
            let click_key = key.clone();
            // Return in a child can pass through the row on its way to the default button.
            let row_focus = (matches!(kind, "ListItem" | "Row") && lists::has_control(n)).then(olo_kit::FocusHandle::new);
            if let Some(focus) = &row_focus {
                element = element.with_focus_handle(focus);
            }
            let target = key.clone();
            let p = theme::palette();
            let hover = n.color("hover").unwrap_or_else(|| style::c(p.shade(p.list_background, 1.08)));
            let active = style::c(p.list_selected_background);
            element = element
                .tab_stop()
                .agent(role(n, if matches!(kind, "Row" | "ListItem") { "ListItem" } else { "Button" }), title(n))
                .agent_selected(Some(selected))
                .focus(|s| s.bg(hover))
                .active(|s| s.bg(active))
                .on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
                    if !e.standard_click() {
                        return;
                    }
                    cx.stop_propagation();
                    if list_item && lists::mixed_click(w, &click_key, e, cx) {
                        return;
                    }
                    if twice && e.click_count() == 2 {
                        w.invoke(&target, "double_press", vec![], cx);
                    } else if presses {
                        w.invoke(&target, "press", vec![], cx);
                    }
                }))
                .on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
                    let k = &e.keystroke;
                    if !k.composing && !k.modifiers.modified() && matches!(k.key.as_str(), "enter" | "space") && row_focus.as_ref().is_none_or(|f| f.is_focused(cx)) {
                        cx.stop_propagation();
                        if e.is_held {
                            return;
                        }
                        if list_item && lists::mixed_action(w, &key, k.key == "enter", cx) {
                            return;
                        }
                        let action = if twice && (k.key == "enter" || !presses) { "double_press" } else { "press" };
                        w.invoke(&key, action, vec![], cx);
                    }
                }));
            if selected {
                element = element.bg(active);
            } else {
                element = element.hover(|s| s.bg(hover));
            }
        }
        gestures::bind(element, n, gestures, cx)
    }
}

// Only map roles the native tree understands. A script cannot invent
// a window, a password field or a menu over another app's controls.
fn role(n: &Node, fallback: &'static str) -> &'static str {
    match n.string("role") {
        "button" => "Button",
        "link" => "Link",
        "tab" => "Tab",
        "heading" => "Heading",
        "image" | "icon" => "Image",
        "label" => "Label",
        "status" => "Status",
        "list" => "List",
        "listitem" | "list_item" => "ListItem",
        "table" => "Table",
        "row" => "Row",
        "cell" => "Cell",
        "column_header" => "ColumnHeader",
        "row_header" => "RowHeader",
        "group" => "Group",
        _ => fallback,
    }
}

pub(crate) fn title(n: &Node) -> String {
    if !n.label().is_empty() {
        return n.label().to_owned();
    }
    if n.kind == "Breakdown" {
        return n.kind.clone();
    }
    if let Some(child) = n.children.iter().find(|child| !child.flag("secret") && !child.flag("hidden") && !child.label().is_empty()) {
        return child.label().to_owned();
    }
    if n.kind == "Icon" { n.string("icon").to_owned() } else { n.kind.clone() }
}

fn describe(mut e: Element, n: &Node) -> Element {
    let interactive = gestures::enabled(n);
    if n.flag("secret") || n.flag("hidden") && !interactive {
        return e;
    }
    let named = !n.string("name").is_empty() || !n.string("role").is_empty() || n.props.contains_key("value");
    let base = match n.kind.as_str() {
        "Button" => "Button",
        "Check" | "Switch" => {
            if named {
                e = e.agent("CheckBox", title(n)).agent_checked(Some(n.flag("on")));
            }
            return e;
        }
        "Rows" => "List",
        "ListItem" if n.flag("inactive_row") => "ListItem",
        "Table" | "DataTable" => "Table",
        _ if scrolls(n) => "List",
        _ if interactive => "Button",
        "Preview" => "Image",
        "Icon" if named => "Image",
        "Keypad" | "Confirmation" | "Progress" | "Property" | "Metric" | "Dashboard" | "Row" | "Column" | "Rich" | "Workspace" | "Pane" | "Panel" | "Section" | "Form" | "Labeled" | "FieldRow"
        | "Toolbar" | "TabBar" | "ActionBar" | "Split" | "ListItem" | "EmptyState"
            if named =>
        {
            "Group"
        }
        "Text" | "Span" | "Help" if named => "Label",
        _ => return e,
    };
    let kind = role(n, base);
    e = e.agent(kind, title(n));
    if let Some(value) = n.props.get("value").or_else(|| n.props.get("reading")).and_then(Value::as_str) {
        e = e.agent_value(value.to_owned());
    } else if matches!(n.kind.as_str(), "Text" | "Span" | "Help") {
        e = e.agent_value(n.string("content").to_owned());
    }
    if n.props.contains_key("selected") {
        e = e.agent_selected(Some(n.flag("selected")));
    }
    if n.flag("disabled") {
        e = e.disabled(true);
    }
    e
}

// Rows.height measures one row. The enclosing list still fills its pane.
fn control_height(n: &Node) -> Option<f32> {
    if n.kind == "Rows" { None } else { n.number("height") }
}

fn dimensions(mut e: Element, n: &Node) -> Element {
    if let Some(grow) = n.number("grow").filter(|g| *g > 0.0) {
        e = e.flex_1().min_h_0().min_w_0();
        e.style().flex_grow = Some(grow);
    }
    if let Some(shrink) = n.number("shrink") {
        e.style().flex_shrink = Some(shrink);
    }
    if let Some(w) = n.number("width") {
        e = e.w(px(w));
    }
    if let Some(h) = control_height(n) {
        e = e.h(px(h));
    }
    if let Some(w) = n.number("min_width") {
        e = e.min_w(px(w));
    }
    if let Some(h) = n.number("min_height") {
        e = e.min_h(px(h));
    }
    if let Some(w) = n.number("max_width") {
        e = e.max_w(px(w));
    }
    if let Some(h) = n.number("max_height") {
        e = e.max_h(px(h));
    }
    if let Some(w) = n.number("fill_width") {
        e = e.w(relative(w.min(1.0)));
    }
    if let Some(h) = n.number("fill_height") {
        e = e.h(relative(h.min(1.0)));
    }
    if !matches!(n.kind.as_str(), "Column" | "Row" | "Rich") {
        e = padding(e, n);
    }
    if let Some(pad) = n.number("margin") {
        e = e.m(px(pad));
    }
    if let Some(x) = n.number("margin_x") {
        e = e.mx(px(x));
    }
    if let Some(y) = n.number("margin_y") {
        e = e.my(px(y));
    }
    if let Some(x) = n.number("margin_left") {
        e = e.ml(px(x));
    }
    if let Some(x) = n.number("margin_right") {
        e = e.mr(px(x));
    }
    if let Some(y) = n.number("margin_top") {
        e = e.mt(px(y));
    }
    if let Some(y) = n.number("margin_bottom") {
        e = e.mb(px(y));
    }
    if let Some(color) = n.color("fill") {
        e = e.bg(color);
    }
    if let Some(color) = n.color("hover") {
        e = e.hover(|s| s.bg(color));
    }
    if let Some(color) = n.color("border") {
        e = e.border(px(n.number("border_width").unwrap_or(1.0))).border_color(color);
    }
    if n.flag("clip") {
        e = e.overflow_hidden();
    }
    e
}

fn padding(mut e: Element, n: &Node) -> Element {
    if let Some(pad) = n.number("pad") {
        e = e.p(px(pad));
    }
    if let Some(x) = n.number("pad_x") {
        e = e.px(px(x));
    }
    if let Some(y) = n.number("pad_y") {
        e = e.py(px(y));
    }
    if let Some(x) = n.number("pad_left") {
        e = e.pl(px(x));
    }
    if let Some(x) = n.number("pad_right") {
        e = e.pr(px(x));
    }
    if let Some(y) = n.number("pad_top") {
        e = e.pt(px(y));
    }
    if let Some(y) = n.number("pad_bottom") {
        e = e.pb(px(y));
    }
    e
}

fn stack(n: &Node) -> Element {
    let mut e = div().flex();
    if !matches!(n.kind.as_str(), "Row" | "Rich") {
        e = e.flex_col();
    }
    if n.flag("wrap") {
        e = e.flex_wrap();
    }
    if let Some(gap) = n.number("gap") {
        e = e.gap(px(gap));
    }
    e = padding(e, n);
    e = match n.string("align") {
        "start" => e.items_start(),
        "center" => e.items_center(),
        "end" => e.items_end(),
        "baseline" => e.items_baseline(),
        _ => e,
    };
    match n.string("justify") {
        "center" => e.justify_center(),
        "end" => e.justify_end(),
        "between" => e.justify_between(),
        _ => e,
    }
}

fn label_size(n: &Node, flow: Flow<'_>) -> f32 {
    if flow.solo && n.number("size").is_none() {
        style::TITLE_SIZE
    } else if flow.headline && !flow.short() && n.number("size").is_none() {
        style::LEAD_SIZE + 3.
    } else if flow.featured {
        style::LEAD_SIZE
    } else {
        n.font_size()
    }
}

fn text(n: &Node, row: bool, selected: bool, flow: Flow<'_>) -> Element {
    let content = n.string("content");
    let cut = !row || flow.flexible || flow.right || n.number("grow").is_some() || n.number("width").is_some();
    let size = label_size(n, flow);
    let mut label = StringView::new(content.to_owned())
        .size(size)
        .bold(layout::bold(n) || flow.heading || flow.featured)
        .mono(n.flag("mono") || layout::numeric(n))
        .right(n.string("align") == "end" || (flow.right && n.string("align").is_empty()))
        .centred(n.string("align") == "center" || ((flow.center || flow.solo) && n.string("align").is_empty()))
        .cut(cut);
    if let Some(font) = flow.item_font {
        // Use one baseline for the first line, including a larger count.
        // A larger caption keeps its own baseline on the next line.
        label = label.beside(font.max(size));
    } else if flow.featured || flow.beside_plain {
        label = label.beside(style::PLAIN_SIZE);
    }
    if let Some(h) = flow.line_height {
        label = label.height(h);
    } else if flow.meter {
        label = label.height(m::LABEL_ROW);
    } else if !row && (flow.center || flow.wrap) && n.usize("lines") == 0 {
        label = label.lines(3);
    } else if n.usize("lines") > 1 {
        label = label.lines(n.usize("lines"));
    }
    if selected {
        label = label.color(style::c(theme::palette().list_selected_item_text));
    } else if let Some(color) = n.color("color") {
        label = label.color(color);
    }
    if n.flag("hidden")
        || flow.row_label
        || (flow.list_row && lists::heading(n))
        || !n.string("name").is_empty()
        || !n.string("role").is_empty()
        || n.props.contains_key("value")
        || gestures::enabled(n)
        || !n.callbacks.is_empty()
    {
        label = label.unlabelled();
    }
    // The string view paints a canvas. Apply padding to its container
    // so both the text and the focus background get their own bounds.
    if n.props.keys().any(|name| name == "pad" || name.starts_with("pad_")) { div().flex().flex_col().justify_center().min_w_0().child(label) } else { label.into_element() }
}
