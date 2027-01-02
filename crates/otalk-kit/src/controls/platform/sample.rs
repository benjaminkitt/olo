//! A preview can show how a proposed set of parts fits together without
//! mounting an editor. The drawings hold no callbacks, document handles
//! or service requests. A comparison can put the simulated app's section
//! chooser beside the drawing.

mod activity;
mod compare;
mod databases;
mod draw;
mod fontbook;
mod inspectors;
mod login;
mod paint;
mod recorder;
mod strips;
mod tables;
mod terminal;
mod vault;

use self::{inspectors::Detail, strips::Mark};
use super::*;
use olo_activity::{ExampleSeries, Section, example_series};
use olo_kit::{
    Bounds, FontWeight, Hsla, Painter, PathBuilder,
    palette::{Hue, Palette},
    widgets::charts,
    words::tr,
};
pub(crate) use vault::choices as vault_choices;

type Rect = Bounds<Pixels>;

#[derive(Hash)]
enum Piece {
    Stack(bool, Vec<Self>),
    Strip(Vec<Mark>),
    Bar(Vec<Mark>),
    Toolbar { labels: Vec<&'static str>, menu: bool },
    Options(Vec<Mark>),
    Rail(Vec<Mark>),
    Navigation(Vec<Section>, Section, Option<u16>),
    RexNavigator(Vec<Detail>),
    Tiles(usize, Vec<Self>),
    MonitorPage(Box<Self>),
    Panel(Vec<Detail>, u16),
    Art(Scene),
}

#[derive(Hash)]
enum Scene {
    Drawing,
    Painting(u8, bool, bool),
    Sheet(bool),
    Wave(bool, bool, bool, WaveScale),
    Comparison(compare::Preview),
    Records(bool, bool),
    Sql(usize, bool),
    Specimen(fontbook::Preview),
    Folder(bool),
    Processes(usize),
    Facts(olo_activity::ExampleDetail),
    CollectionGraph(Vec<&'static str>),
    Reading(&'static str, String, bool, Vec<&'static str>, Option<activity::Tile>),
    Disk,
    Usage,
    Desktop,
    Login(login::Preview),
    Console(Option<olo_rex::PaneHeader>),
    Vault { source: bool, rex: bool },
}

#[derive(Hash, Clone, Copy)]
enum WaveScale {
    Linear,
    Peak,
    Quiet,
}

fn visible(n: &Node) -> bool {
    !n.flag("hidden") && !n.flag("away") && !n.flag("secret")
}

fn label(n: &Node) -> &'static str {
    match n.kind.as_str() {
        "DocumentModel" => match n.string("provider") {
            "paint" => tr("Paint"),
            "tables" => tr("Tables"),
            "recorder" => tr("Sound Recorder"),
            "databases" => tr("Databases"),
            "fontbook" => tr("Font Book"),
            "compare" => tr("Compare"),
            "draw" => tr("Draw"),
            _ => tr("Document"),
        },
        "VectorCanvas" => tr("Draw"),
        "PaintCanvas" => tr("Paint"),
        "WaveEditor" => tr("Sound Recorder"),
        "SheetEditor" => tr("Tables"),
        "DatabaseBrowser" => tr("Databases"),
        "ComparisonView" => tr("Compare"),
        "FontBrowser" => tr("Font Book"),
        "FolderModel" | "FolderView" => tr("Tracker"),
        "MonitorModel" | "ActivityBrowser" => tr("Activity"),
        "DisplayModel" | "RemoteDisplay" => tr("Remote Desktop"),
        "UsageModel" | "UsageMap" | "VolumePicker" => tr("DiskUsage"),
        "TerminalLayout" => tr("Terminal"),
        "VaultModel" | "RexVault" => tr("Secrets Vault"),
        _ => tr("Screenshot"),
    }
}

fn reading(keys: &[&str], plot: bool) -> Scene {
    reading_with_tile(keys, plot, None)
}

fn reading_with_tile(keys: &[&str], plot: bool, tile_info: Option<activity::Tile>) -> Scene {
    let tile = keys.first().copied().unwrap_or("CPU");
    let keys = match tile {
        "CPU" => &["cpu", "cpu-system", "cpu-iowait"][..],
        "Memory" => &["memory", "cached"],
        "Network" => &["net-rx", "net-tx"],
        "Disks" => &["disk-read", "disk-write"],
        "GPU" => &["gpu-busy"],
        "Sensors" => &["battery"],
        _ => keys,
    };
    let mut available = keys.iter().take(8).filter_map(|k| example_series(k));
    let Some(main) = available.next() else {
        // The example notebook has no clocks or power counters for some
        // devices. Show the missing measurement without drawing made-up data.
        let name = match tile {
            "cpu-freq" => tr("CPU frequency"),
            "gpu-power" => tr("GPU"),
            "psi-cpu" => tr("CPU pressure"),
            "psi-memory" | "psi-memory-full" => tr("Memory pressure"),
            "psi-io" | "psi-io-full" => tr("I/O pressure"),
            _ => tr("Activity"),
        };
        return Scene::Reading(name, tr("Unavailable").into(), false, vec![], None);
    };
    let sources: Vec<_> = std::iter::once(main).chain(available).map(|s| s.key).collect();
    let mut value = main.values[60];
    // A tile totals both directions. The heading of a custom graph
    // shows its first available reading, as in the open monitor.
    let name = match tile {
        "Network" | "Disks" => {
            if let Some(other) = sources.get(1).and_then(|k| example_series(k)) {
                value += other.values[60];
            }
            if tile == "Network" { tr("Network") } else { tr("Disks") }
        }
        "Sensors" => tr("Battery"),
        "temperature" => tr("Temperature"),
        _ => tr(main.name),
    };
    Scene::Reading(name, main.format(value), plot, sources, tile_info)
}

fn navigation_width(n: &Node) -> f32 {
    n.children.iter().take(256).find(|part| part.kind == "MonitorNavigation" && visible(part)).and_then(|part| part.number("width")).unwrap_or(olo_activity::SIDEBAR_WIDTH).clamp(132., 296.)
}

fn navigation(n: &Node) -> Piece {
    let selected = Section::ALL.into_iter().find(|s| s.name().eq_ignore_ascii_case(n.string("section"))).unwrap_or_default();
    let mut order = Section::ALL.to_vec();
    if let Some(names) = n.props.get("sections").and_then(Value::as_array) {
        order.sort_by_key(|s| names.iter().take(32).position(|v| v.as_str().is_some_and(|k| k.eq_ignore_ascii_case(s.name()))).unwrap_or(usize::MAX));
    }
    // A ReadingGrid has the same wide sidebar and narrow layout as Overview.
    // Keep the legacy browser's compact navigator in the small gallery.
    let width = n.children.iter().take(256).any(|part| part.kind == "ReadingGrid" && visible(part)).then(|| navigation_width(n) as u16);
    Piece::Navigation(order, selected, width)
}

// The older browser supplies a section and an order, with no child parts.
fn browser(n: &Node) -> Piece {
    let side = navigation(n);
    let card = |key: &str| Piece::Art(reading(&[key], true));
    let processes = || Piece::Art(Scene::Processes(6));
    let detail = |names: &[&str]| names.iter().filter_map(|name| activity::detail(name).map(Piece::Art)).collect();
    let body = match n.string("section") {
        "Processes" => vec![processes()],
        "Supervisor" => detail(&["SupervisorStatus", "SupervisorFindings", "BackgroundJobs"]),
        "Displays" => detail(&["DisplayFrames", "FrameCapture"]),
        "Inputs" => detail(&["PointerReports", "TouchpadReports", "InputCounts"]),
        "AI" => detail(&["CommandSuggestions", "SuggestionLatency", "SuggestionTraining"]),
        "System" => detail(&["ComputerInfo", "ResourcePressure", "KernelSettings"]),
        "Graphs" => activity::collection(),
        "CPU" => detail(&["ProcessorUse", "ProcessorCores", "SystemLoad"]),
        "Memory" => detail(&["MemoryUse", "CompressedSwap", "MemoryPressure", "MemoryCounters"]),
        "Disks" => detail(&["DriveActivity", "VolumeSpace", "StoragePressure"]),
        "Network" => detail(&["NetworkLinks", "NetworkPrograms", "NetworkConnections"]),
        "GPU" => detail(&["GraphicsLoad", "GraphicsReadings", "GraphicsPrograms"]),
        "Sensors" => detail(&["BatteryLevel", "FanSpeeds", "SensorReadings"]),
        _ => vec![Piece::Tiles(3, ["CPU", "Memory", "Network", "Disks", "GPU", "Sensors"].map(card).into()), processes()],
    };
    Piece::Stack(true, vec![side, activity::page(body)])
}

// An ordinary control that the app adds among the provider's parts. It can
// be all that a change adds, so a comparison has to show it.
fn plain(n: &Node) -> Option<Mark> {
    // A row shows one line. Never measure a long text whole.
    let line = |s: &str| s.lines().map(str::trim).find(|s| !s.is_empty()).map(|s| s.chars().take(160).collect::<String>());
    Some(match n.kind.as_str() {
        "Text" | "Help" => Mark::Words(line(n.string("content"))?),
        "Button" => Mark::Button(line(n.menu_caption())?, !n.flag("disabled")),
        "Check" | "Switch" => Mark::Check(line(n.menu_caption())?, n.flag("on")),
        "Choices" => Mark::Field(line(n.props.get("options")?.get(n.usize("chosen"))?.as_str()?)?),
        _ => return None,
    })
}

struct Layout<'a> {
    root: &'a Node,
    provider: &'a str,
    mode: &'a str,
    remaining: usize,
}

impl Layout<'_> {
    fn mark(&self, n: &Node) -> Option<Mark> {
        // Use the public vocabulary of the provider, including when its
        // controls appear in a new app or a mixed workspace.
        let mark = match self.provider {
            "draw" => draw::mark(n, self.mode),
            "recorder" => recorder::mark(n, self.mode),
            "tables" => tables::mark(n, self.mode),
            "compare" => compare::mark(n, self.mode),
            "databases" => databases::mark(n, self.mode),
            "fontbook" => fontbook::mark(n, self.mode),
            "paint" => paint::mark(n, self.mode),
            _ => None,
        };
        if mark.is_some() {
            return mark;
        }
        Some(match n.kind.as_str() {
            "ToolButton" => Mark::Icon(super::models::preview_icon(self.provider, n.string("command"), n.string("icon"))?),
            "Line" => Mark::Line,
            "Space" => Mark::Space,
            "VectorWidth" => Mark::Text("3 pt".into()),
            "RemoteDimensions" => Mark::Text("960 × 600".into()),
            "ArtboardPicker" => Mark::Field(format!("{} 1", tr("Page"))),
            "FolderHome" => Mark::Icon("folder"),
            "FolderBack" => Mark::Tool("←", false),
            "FolderForward" => Mark::Tool("→", false),
            "FolderUp" => Mark::Tool("↑", false),
            "FolderRefresh" => Mark::Tool("↻", false),
            "FolderLocation" | "UsagePath" => Mark::Text(tr("Home").into()),
            "FolderCount" => Mark::Text("4".into()),
            "FolderFreeSpace" => Mark::Text("48 GB".into()),
            "ProcessSearch" => Mark::Search(tr("Search: name, command, user:, state:, kind:"), tr("Search")),
            "ProcessFilters" => Mark::Group([("User", "Everyone"), ("State", "Any State"), ("Kind", "All Kinds")].map(|(name, value)| Mark::Filter(tr(name), tr(value))).into()),
            "ProcessTree" => Mark::Toggle(tr("Tree"), false),
            "InspectProcess" => Mark::DisabledAction(tr("Inspect")),
            "QuitProcess" => Mark::DisabledAction(tr("Quit")),
            "ForceQuitProcess" => Mark::DisabledAction(tr("Force Quit…")),
            "ConnectedComputer" => Mark::Text("studio.example".into()),
            "DisconnectButton" => Mark::Text(tr("Disconnect").into()),
            "VectorFileStatus" | "BitmapTitle" => Mark::Text(tr("Untitled").into()),
            _ => return plain(n),
        })
    }

    fn piece(&mut self, n: &Node, depth: usize) -> Option<Piece> {
        if self.remaining == 0 || depth > 16 || !visible(n) {
            return None;
        }
        self.remaining -= 1;
        let children = || n.children.iter().filter(|c| visible(c)).take(256);
        let kind = n.kind.as_str();
        let group = |parts: Vec<Piece>, across| (!parts.is_empty()).then_some(Piece::Stack(across, parts));
        let selected = self.mode.split(['/', ':']).next().unwrap_or("");
        let scene = match kind {
            "VectorCanvas" | "VectorPage" => Scene::Drawing,
            "PaintCanvas" | "BitmapSurface" => {
                let width = self.mode.split_once('/').and_then(|(_, s)| s.parse::<u8>().ok()).unwrap_or(5);
                // Pixel remembers the previous brush width but always draws one pixel.
                let width = if selected == "pixel" { 1 } else { width.clamp(1, 49) };
                Scene::Painting(width, selected == "erase", selected == "airbrush")
            }
            "SheetEditor" | "SheetGrid" => Scene::Sheet(n.flag("formulas") || self.mode == "formulas"),
            "WaveEditor" | "TrackTimeline" => {
                let scale = match selected {
                    "auto" => WaveScale::Peak,
                    "quiet" => WaveScale::Quiet,
                    _ => WaveScale::Linear,
                };
                let [ruler, markers, channels] = ["ruler", "markers", "channels"].map(|key| !n.props.contains_key(key) || n.flag(key));
                Scene::Wave(ruler, markers, channels, scale)
            }
            "ComparisonView" | "DiffEditor" | "DiffLines" | "FolderEntries" | "ComparedImage" => {
                let mode = if self.mode.is_empty() { "files" } else { self.mode };
                Scene::Comparison(compare::scene(n, mode)?)
            }
            "DatabaseBrowser" | "DataGrid" => Scene::Records(n.string("source") == "columns" || self.mode == "schema", n.flag("compact")),
            "SqlEditor" => Scene::Sql(n.number("lines").unwrap_or(5.).clamp(1., 16.) as usize, false),
            "SchemaDefinition" => Scene::Sql(4, true),
            "FontBrowser" | "FontProof" => {
                let mode = if self.mode.is_empty() { "specimen" } else { self.mode };
                Scene::Specimen(fontbook::scene(n, mode)?)
            }
            "FolderView" | "FolderItems" => Scene::Folder(self.mode == "icons"),
            "RemoteScreen" | "RemoteDisplay" | "CapturePreview" => Scene::Desktop,
            "DisplayLogin" => Scene::Login(login::Preview::new(n, self.root)),
            "TerminalLayout" => return Some(terminal::workspace(n)),
            "VaultModel" | "RexVault" => return Some(vault::example(n)),
            "VolumePicker" | "UsageRings" | "UsageMap" => Scene::Disk,
            "UsageList" => Scene::Usage,
            "ActivityBrowser" => return Some(browser(n)),
            "MonitorNavigation" => return Some(navigation(self.root)),
            "BusyProcesses" => Scene::Processes(match n.usize("rows") {
                0 => 6,
                r => r.min(12),
            }),
            "ProcessList" => Scene::Processes(olo_activity::EXAMPLE_PROCESSES.len()),
            "ResourceValue" => reading(&[n.string("source")], false),
            "ResourceTile" => {
                let enabled = |key: &str| !n.props.contains_key(key) || n.flag(key);
                let source = n.string("source");
                let tile = activity::Tile::new(source, enabled("caption"), enabled("legend"));
                reading_with_tile(&[source], enabled("graph"), tile)
            }
            "ResourceGraph" => {
                let keys = n.props.get("sources").and_then(Value::as_array).into_iter().flatten().take(8).filter_map(Value::as_str).collect::<Vec<_>>();
                let legend = !n.props.contains_key("legend") || n.flag("legend");
                reading_with_tile(&keys, true, legend.then(activity::Tile::graph))
            }
            "GraphCollection" => return group(activity::collection(), false),
            // The example GPU exposes only its memory counter.
            "GraphicsReadings" if n.props.get("memory").is_some_and(|v| v == false) => return None,
            "VectorPalette" | "BitmapToolbox" => {
                // A tool's cell is square. Words wouldn't fit in one.
                let tools = children().take(32).filter(|child| plain(child).is_none()).filter_map(|child| self.mark(child)).collect::<Vec<_>>();
                return (!tools.is_empty()).then_some(Piece::Rail(tools));
            }
            "VectorInspector" | "BitmapInspector" | "SheetInspector" | "ComparisonInspector" | "AudioInspector" | "TableNavigator" | "FontPanel" | "FontList" => {
                return self.inspector(n, depth);
            }
            "ReadingGrid" => {
                let cols = match n.usize("columns") {
                    0 => 3,
                    n => n.min(4),
                };
                let cells = children().filter_map(|c| self.piece(c, depth + 1)).collect::<Vec<_>>();
                return (!cells.is_empty()).then_some(Piece::Tiles(cols, cells));
            }
            _ => {
                if self.root.kind == "MonitorModel"
                    && let Some(scene) = activity::detail(kind)
                {
                    return Some(Piece::Art(scene));
                }
                if let Some(m) = self.mark(n) {
                    let mut marks = Vec::new();
                    m.append(&mut marks);
                    return (!marks.is_empty()).then_some(Piece::Strip(marks));
                }
                let across = matches!(
                    kind,
                    "Row"
                        | "ToolStrip"
                        | "VectorPickers"
                        | "VectorDesk"
                        | "VectorStatus"
                        | "BitmapDesk"
                        | "BitmapStatus"
                        | "SheetSplit"
                        | "DatabaseSplit"
                        | "AudioWorkspace"
                        | "AudioTransport"
                        | "ComparisonArea"
                        | "FontSplit"
                        | "UsageSplit"
                        | "FolderNavigator"
                        | "FolderStatus"
                        | "DisplayBar"
                        | "ProcessActions"
                        | "ProcessTools"
                );
                let mut parts = Vec::new();
                // The native split shows one tab at a time.
                let family_panel = children().find(|c| c.kind == "FontPanel" && c.string("page") == "families").or_else(|| children().find(|c| c.kind == "FontPanel"));
                for c in children() {
                    if self.remaining == 0 {
                        break;
                    }
                    if c.kind == "FontPanel" && !family_panel.is_some_and(|p| std::ptr::eq(p, c)) {
                        continue;
                    }
                    if c.kind == "FolderNavigator" && n.props.get("navigator").is_some_and(|v| v == false) {
                        continue;
                    }
                    if c.kind == "ToolStrip" && !c.string("scope").is_empty() && !(kind == "VectorPickers" && c.string("scope") == "selection") {
                        continue;
                    }
                    if c.kind == "DisplayLogin" && n.string("value") == "connected" {
                        continue;
                    }
                    if kind == "DisplayModel" && n.string("value") != "connected" && c.kind != "DisplayLogin" {
                        continue;
                    }
                    if self.provider == "databases" && matches!(c.kind.as_str(), "DatabaseStart" | "RelationshipInspector" | "TransactionReview") {
                        continue;
                    }
                    if c.kind == "TableNavigator" && n.props.get("show_tables").is_some_and(|a| a == false) {
                        continue;
                    }
                    let Some(part) = self.piece(c, depth + 1) else { continue };
                    if across && let Piece::Strip(marks) = part {
                        if let Some(Piece::Strip(tail)) = parts.last_mut() { tail.extend(marks) } else { parts.push(Piece::Strip(marks)) }
                    } else {
                        parts.push(part)
                    }
                }
                if (kind == "MonitorModel" && !parts.is_empty()) || (kind == "ComparisonArea" && parts.len() > 1) {
                    let column = |items| if kind == "MonitorModel" { activity::page(items) } else { Piece::Stack(false, items) };
                    if let Some(index) = parts.iter().position(|part| matches!(part, Piece::Panel(..) | Piece::Navigation(..))) {
                        let side = parts.remove(index);
                        if parts.is_empty() {
                            return Some(side);
                        }
                        let body = column(parts);
                        return group(if index == 0 { vec![side, body] } else { vec![body, side] }, true);
                    }
                    return Some(column(parts));
                }
                if parts.len() == 1 {
                    let part = parts.pop()?;
                    if matches!(kind, "FolderNavigator" | "FolderStatus" | "ProcessTools" | "ProcessActions")
                        && let Piece::Strip(mut marks) = part
                    {
                        // Tracker puts the count and free space at opposite ends in the chosen order.
                        if kind == "FolderStatus" && marks.len() == 2 {
                            marks.insert(1, Mark::Space);
                        }
                        return Some(Piece::Bar(marks));
                    }
                    return Some(part);
                }
                return group(parts, across);
            }
        };
        Some(Piece::Art(scene))
    }
}

fn slice(b: Rect, across: bool, offset: f32, length: f32) -> Rect {
    if across {
        Rect::from_corners(point(b.left() + px(offset), b.top()), point(b.left() + px(offset + length), b.bottom()))
    } else {
        Rect::from_corners(point(b.left(), b.top() + px(offset)), point(b.right(), b.top() + px(offset + length)))
    }
}

fn well(g: &Painter, b: Rect) -> Rect {
    style::inset(g, style::inset(g, b, 1.), 2.)
}

fn text(g: &mut Painter, b: Rect, value: &str, align: style::Align, bold: bool, ink: Hsla) {
    if b.size.height < px(m::LABEL_ROW) || b.size.width < px(m::LABEL_ROW) {
        return;
    }
    let x = match align {
        style::Align::Left => b.left() + px(4.),
        style::Align::Center => b.center().x,
        style::Align::Right => b.right() - px(4.),
    };
    let font = style::ui_font(if bold { FontWeight::BOLD } else { FontWeight::NORMAL });
    style::label_fit(g, x, b.center().y, align, value.to_owned(), style::SMALL_SIZE, font, ink, b.size.width - px(8.));
}

fn icon_middle(g: &Painter, row: Rect) -> Pixels {
    style::baseline_at(g, row.center().y, style::SMALL_SIZE) - px(style::SMALL_SIZE * style::CAP_HEIGHT * 0.5)
}

fn measure(label: &str) -> f32 {
    f32::from(style::text_width(label.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil()
}

// Accessible previews expose the same inert sample that the person sees.
// They can't focus a field or activate an example command.
fn describe(g: &mut Painter, bounds: Rect, role: &'static str, label: &str, value: Option<&str>) {
    g.agent(olo_kit::agent::Node { role, name: Some(label.to_owned().into()), value: value.map(|s| s.to_owned().into()), bounds, enabled: false, clickable: false, ..Default::default() });
}

impl Piece {
    // The query editor and its Run controls share one row. Its preferred
    // height comes from the requested line count, even inside a Row.
    fn sql_lines(&self) -> Option<usize> {
        match self {
            Self::Art(Scene::Sql(lines, _)) => Some(*lines),
            Self::Stack(true, parts) => parts.iter().find_map(Self::sql_lines),
            _ => None,
        }
    }

    fn paint(&self, g: &mut Painter, b: Rect, p: &Palette) {
        if b.size.width < px(8.) || b.size.height < px(8.) {
            return;
        }
        match self {
            Self::Art(scene) => scene.paint(g, b, p),
            Self::Strip(items) => strips::paint(g, b, p, items),
            Self::Bar(items) => {
                // Leave the folder or process list at full width. Only the bars need an inset.
                let row = slice(b, true, m::SPACING, (f32::from(b.size.width) - 2. * m::SPACING).max(0.));
                // Give one-line status labels their own height and keep
                // a full gap below them, including when only the count fits.
                let (top, height) =
                    if items.iter().all(|mark| matches!(mark, Mark::Text(_) | Mark::Space)) { (m::TOOLBAR_HEIGHT - m::SPACING - m::LABEL_ROW, m::LABEL_ROW) } else { (m::TIGHT, m::CONTROL_HEIGHT) };
                strips::bar(g, slice(row, false, top, height), p, items, f32::from(b.size.height));
            }
            Self::Toolbar { labels, menu } => strips::toolbar(g, slice(b, false, m::TIGHT, m::CONTROL_HEIGHT), p, labels, *menu),
            Self::Options(items) => {
                strips::controls(g, b, p, items);
            }
            Self::Rail(items) => strips::rail(g, b, p, items),
            Self::Navigation(items, current, _) => {
                // Use the same top and row height as the neighbouring tile.
                let pane = well(g, b);
                olo_kit::review::own_grid(g, pane);
                for (i, section) in items.iter().enumerate() {
                    let top = i as f32 * m::LIST_ROW;
                    if pane.size.height < px(top + m::LIST_ROW) {
                        break;
                    }
                    let row = slice(pane, false, top, m::LIST_ROW);
                    let active = section == current;
                    let title = tr(section.name());
                    if active {
                        style::fill_rect(g, row, style::c(p.list_selected_background))
                    }
                    let icon = if row.size.width >= px(98.) { m::LIST_ROW } else { 0. };
                    if icon > 0. {
                        let at = point(slice(row, true, 0., icon).center().x, icon_middle(g, row));
                        icons::paint(g, style::snap_centred(g, at, 16., 16.), section.icon());
                    }
                    let label = slice(row, true, icon, f32::from(row.size.width) - icon);
                    text(g, label, title, style::Align::Left, active, style::c(if active { p.list_selected_item_text } else { p.panel_text }));
                    g.agent(olo_kit::agent::Node { role: "ListItem", name: Some(title.into()), selected: Some(active), enabled: false, bounds: row, ..Default::default() });
                }
            }
            Self::MonitorPage(body) => activity::paint_page(g, activity::area(b, body), p, body),
            Self::Tiles(max, items) => activity::tiles(g, b, p, *max, items),
            Self::Panel(items, _) | Self::RexNavigator(items) => inspectors::paint(g, b, p, items),
            Self::Stack(across, items) => {
                let len = f32::from(if *across { b.size.width } else { b.size.height });
                if let [cards @ Self::Tiles(max, tiles), Self::Art(Scene::Processes(_))] = items.as_slice()
                    && !*across
                    && activity::fold_processes(b, *max, tiles.len())
                {
                    cards.paint(g, b, p);
                    return;
                }
                // Reading tiles share their own row and column grid.
                if *across && items.iter().all(|part| matches!(part, Self::Art(Scene::Reading(..)))) {
                    olo_kit::review::own_grid(g, b);
                }
                // When a merge has only room for the result, the live
                // workspace also folds the pair of source editors.
                let result_only = !*across && len <= 196. && items.iter().any(|c| matches!(c, Self::Art(Scene::Comparison(compare::Preview::Merge))));
                let visible = items.iter().filter(|c| match c {
                    Self::Navigation(_, _, Some(side)) if *across => olo_activity::section_layout(len, f32::from(*side)).0,
                    Self::Panel(_, required) if *across => len >= f32::from(*required),
                    Self::Rail(marks) if *across => strips::rail_width(marks, b) > 0.,
                    Self::Stack(_, pair) if result_only => !pair.iter().all(|child| matches!(child, Self::Art(Scene::Comparison(compare::Preview::Left | compare::Preview::Right)))),
                    _ => true,
                });
                let extent = |part: &Self| match part {
                    Self::Panel(..) if *across => (len * 0.32).min(208.),
                    // A narrow Rex example still needs room for a translated vault button.
                    Self::RexNavigator(_) if *across => (len * 0.32).clamp(128., 208.),
                    Self::Navigation(_, _, width) if *across => width.map_or((len * 0.30).min(134.), f32::from),
                    Self::Rail(marks) if *across => strips::rail_width(marks, b),
                    Self::Strip(marks) if *across => strips::width(marks),
                    Self::Options(marks) if !*across => strips::control_height(b, marks),
                    Self::Bar(marks) if !*across => strips::bar_height(b, marks),
                    Self::Toolbar { .. } if !*across => m::TOOLBAR_HEIGHT,
                    // Leave room between a raised button or field and the next row.
                    Self::Strip(marks) if !*across => {
                        if marks.iter().any(|m| matches!(m, Mark::Action(_) | Mark::Button(..) | Mark::Field(_) | Mark::Entry(_) | Mark::Hint(..))) {
                            m::CONTROL_HEIGHT + m::TIGHT
                        } else {
                            m::CONTROL_HEIGHT
                        }
                    }
                    Self::Art(Scene::Reading(_, _, false, _, None)) if !*across && items.len() > 1 => m::LIST_ROW,
                    part if !*across && items.len() > 1 => part.sql_lines().map_or(0., |lines| (m::LIST_ROW * lines as f32 + m::TIGHT).min(len * 0.46)),
                    _ => 0.,
                };
                // Fold side and status controls before taking the space
                // needed to see the drawing, grid or readings.
                let count = visible.clone().filter(|c| extent(c) == 0.).count();
                let gap = if count > 1 && len > count as f32 * m::CONTROL_HEIGHT { m::TIGHT } else { 0. };
                let available = len - gap * count.saturating_sub(1) as f32;
                let budget = if count == 0 { available } else { (available - 2. * m::CONTROL_HEIGHT).max(0.) };
                let fit = |c: &Self, left: &mut f32| {
                    let size = extent(c);
                    if size > *left || (matches!(c, Self::Panel(..) | Self::Navigation(..)) && size < 60.) {
                        return 0.;
                    }
                    *left -= size;
                    size
                };
                let mut left = budget;
                for c in visible.clone() {
                    fit(c, &mut left);
                }
                // Keep a sparkline visible in every row of a reading grid
                // when the process table also needs a heading and a row.
                let weight = |part: &Self| match part {
                    Self::Tiles(max, cards) if !*across => {
                        let columns = activity::columns(b, *max, cards.len());
                        (cards.len().div_ceil(columns) as f32 * 0.8).max(1.)
                    }
                    // A result has nine lines including conflict markers.
                    // Leave room for the three lines in each source too.
                    Self::Art(Scene::Comparison(compare::Preview::Merge)) if !*across => 8. / 3.,
                    Self::Stack(false, rows) if !*across && rows.len() > 1 => (rows.len() as f32 * 0.8).max(1.),
                    _ => 1.,
                };
                let total = visible.clone().filter(|c| extent(c) == 0.).map(weight).sum::<f32>();
                let flex = (available - budget + left) / total.max(1.);
                let mut left = budget;
                let mut next = 0.;
                let mut started = false;
                for c in visible {
                    let size = if extent(c) == 0. {
                        if started {
                            next += gap
                        }
                        started = true;
                        flex * weight(c)
                    } else {
                        fit(c, &mut left)
                    };
                    // Footer controls need the extra room above them instead.
                    let inset = if !*across && matches!(c, Self::Strip(_)) && items.last().is_some_and(|last| std::ptr::eq(c, last)) { (size - m::CONTROL_HEIGHT).max(0.) } else { 0. };
                    c.paint(g, slice(b, *across, next + inset, size - inset), p);
                    next += size;
                }
            }
        }
    }
}

fn grid(g: &mut Painter, b: Rect, p: &Palette, cells: &[&[&str]], select: bool) {
    rows(g, b, p, cells, if select { GridColumns::Sheet } else { GridColumns::List }, m::LIST_ROW);
}

enum GridColumns {
    List,
    Sheet,
    Records,
    Schema,
}

fn rows(g: &mut Painter, b: Rect, p: &Palette, cells: &[&[&str]], columns: GridColumns, row: f32) {
    let select = matches!(columns, GridColumns::Sheet);
    let mut cursor = None;
    let rows = cells.len();
    let cols = cells[0].len();
    let width = f32::from(b.size.width);
    let line = style::c(olo_kit::palette::mix(p.document_background, p.document_text, 0.2));
    let start = if select { tables::gutter(width) } else { 0. };
    let step = (width - start) / (cols - usize::from(select)) as f32;
    let height = f32::from(b.size.height);
    let visible = if select { rows } else { rows.min((height / row) as usize) };
    // In a short sheet, shrink the heading and data rows together. Use
    // the normal heading whenever the workbook can fit full-height cells.
    let row = if select && height < row + (rows - 1) as f32 * m::CONTROL_HEIGHT { height / rows as f32 } else { row };
    olo_kit::review::own_grid(g, b);
    // A right edge and the next left edge can round a pixel apart at
    // 1.5×. Use each snapped boundary for both neighbours.
    let mut top = b.top();
    for (i, values) in cells.iter().take(visible).enumerate() {
        let end = if select && i > 0 { row + (height - row) * i as f32 / (rows - 1) as f32 } else { (i + 1) as f32 * row };
        let bottom = style::snap_coord(g, b.top() + px(end));
        let mut left = b.left();
        for (j, value) in values.iter().enumerate() {
            if select && j == 0 && start == 0. {
                continue;
            }
            // Databases gives spare width to the text column between id and value.
            let end = match (&columns, j) {
                (GridColumns::Records, 0) => step.min(2. * m::CONTROL_HEIGHT),
                (GridColumns::Records, 1) => width - step.min(2. * m::CONTROL_HEIGHT),
                _ => start + step * (j + 1 - usize::from(select)) as f32,
            };
            let right = style::snap_coord(g, b.left() + px(end));
            let cell = Rect::from_corners(point(left, top), point(right, bottom));
            left = right;
            let header = i == 0 || (j == 0 && select);
            let current = select && i == 1 && j == 3;
            let selected = current || select && ((i == 0 && j == 3) || (i == 1 && j == 0));
            if header || current {
                style::fill_rect(g, cell, style::c(if selected { p.list_selected_background } else { p.panel_background }))
            }
            let ink = if selected {
                p.list_selected_item_text
            } else if header {
                p.panel_text
            } else {
                p.document_text
            };
            let align = match columns {
                GridColumns::Sheet if header => style::Align::Center,
                GridColumns::Records if j != 1 => style::Align::Right,
                GridColumns::Records | GridColumns::Schema => style::Align::Left,
                _ if j > 0 && !header => style::Align::Right,
                _ => style::Align::Left,
            };
            if !value.is_empty() {
                text(g, cell, value, align, header && (!select || selected), style::c(ink));
            }
            if cell.size.width >= px(m::LABEL_ROW) {
                if header {
                    if !value.is_empty() {
                        g.agent(olo_kit::agent::Node {
                            role: if i == 0 { "ColumnHeader" } else { "RowHeader" },
                            name: Some((*value).to_owned().into()),
                            selected: select.then_some(selected),
                            bounds: cell,
                            ..Default::default()
                        });
                    }
                } else {
                    let name = if select { format!("{}{}", cells[0][j], values[0]) } else { cells[0][j].to_owned() };
                    g.agent(olo_kit::agent::Node {
                        role: "Cell",
                        name: Some(name.into()),
                        value: (!value.is_empty()).then(|| (*value).to_owned().into()),
                        row: Some(i - 1),
                        selected: select.then_some(current),
                        bounds: cell,
                        ..Default::default()
                    });
                }
            }
            if current {
                cursor = Some(cell);
            }
            if j > 0 {
                style::vline(g, cell.left(), cell.top(), cell.bottom(), line)
            }
        }
        if b.bottom() - bottom >= px(m::TIGHT) {
            style::hline_above(g, b.left(), b.right(), bottom, line);
        }
        top = bottom;
    }
    // Draw the selection last so the grid lines leave all four edges intact.
    if let Some(cell) = cursor {
        let color = style::c(p.keyboard_navigation);
        style::frame_rect(g, cell, color);
        if cell.size.width >= px(2. * m::TIGHT) {
            let grip = Rect::from_corners(point(cell.right() - px(m::TIGHT), cell.bottom() - px(m::TIGHT)), cell.bottom_right());
            style::fill_rect(g, grip, color);
        }
    }
}

fn data_grid(g: &mut Painter, b: Rect, p: &Palette, columns: bool, compact: bool) {
    let step = if compact { m::LIST_ROW } else { m::CONTROL_HEIGHT + m::TIGHT };
    if columns {
        let primary = olo_kit::tr!("Primary key {}", 1);
        let schema: &[&[&str]] = &[&[tr("Column"), tr("Type"), tr("Constraints"), tr("Default")], &["id", "INTEGER", &primary, ""], &["name", "TEXT", "NOT NULL", ""], &["value", "INTEGER", "", ""]];
        rows(g, b, p, schema, GridColumns::Schema, step);
    } else {
        rows(g, b, p, &[&["id", "name", "value"], &["1", "Iris", "24"], &["2", "Viola", "13"], &["3", "Aster", "21"]], GridColumns::Records, step);
    }
}

fn sql(g: &mut Painter, b: Rect, p: &Palette, lines: usize, schema: bool) {
    let sample: &[&str] = if schema {
        &["CREATE TABLE flowers (", "  id INTEGER PRIMARY KEY,", "  name TEXT NOT NULL REFERENCES species(name),", "  value INTEGER);"]
    } else if lines == 1 {
        &["SELECT id, name, value FROM flowers ORDER BY id;"]
    } else {
        &["SELECT id, name, value", "FROM flowers ORDER BY id;"]
    };
    let room = (f32::from(b.size.height) / m::LIST_ROW) as usize;
    let font = style::mono_font(FontWeight::NORMAL);
    for (i, &s) in sample.iter().take(room.min(lines)).enumerate() {
        let line = slice(b, false, i as f32 * m::LIST_ROW, m::LIST_ROW);
        if line.size.width < px(m::LABEL_ROW + 2. * m::SPACING) {
            break;
        }
        style::label_fit(g, line.left() + px(m::SPACING), line.center().y, style::Align::Left, s, style::SMALL_SIZE, font.clone(), style::c(p.document_text), line.size.width - px(2. * m::SPACING));
        describe(g, line, "Label", s, None);
    }
}

fn picture(g: &mut Painter, b: Rect, p: &Palette, stroke: u8, erase: bool, airbrush: bool) {
    let pos = |x: f32, y: f32| point(b.left() + b.size.width * x, b.top() + b.size.height * y);
    let paint = |h| style::c(p.hue(h));
    style::fill_rect(g, b, paint(Hue::Blue).opacity(0.13));
    let size = f32::from(b.size.height.min(b.size.width));
    style::dot(g, pos(0.72, 0.25), size * 0.26, paint(Hue::Orange));
    for (shade, points) in [
        (Hue::Blue, &[(0., 0.58), (0.28, 0.18), (0.53, 0.5), (0.62, 0.39), (0.85, 0.64), (1., 0.46), (1., 0.76), (0., 0.76)][..]),
        (Hue::Teal, &[(0., 0.42), (0.38, 0.65), (0.72, 0.49), (1., 0.58), (1., 0.8), (0., 0.8)][..]),
    ] {
        let mut area = PathBuilder::fill();
        let points: Vec<_> = points.iter().map(|&(x, y)| pos(x, y)).collect();
        area.add_polygon(&points, true);
        if let Ok(path) = area.build_for_frame() {
            g.paint_path(path, paint(shade).opacity(0.84))
        }
    }
    // Keep the sample ink visible over the water in dark and night modes.
    let water = if p.is_dark() { style::c(olo_kit::palette::mix(p.hue(Hue::Blue), p.document_text, 0.35)) } else { paint(Hue::Blue).opacity(0.42) };
    style::fill_rect(g, Rect::from_corners(pos(0., 0.72), b.bottom_right()), water);
    let width = f32::from(stroke).min(size * 0.13);
    let color = if erase { style::c(p.document_background) } else { style::c([34, 78, 162, 255]) };
    // A soft brush leaves a feathered edge, while ink at 1 px stays thin.
    let passes = if airbrush { 6 } else { 1 };
    for i in 0..passes {
        let radius = width * (1. - i as f32 / passes as f32);
        let mut path = PathBuilder::stroke(px(radius));
        path.move_to(pos(0.08, 0.77));
        path.cubic_bezier_to(pos(0.90, 0.85), pos(0.27, 0.61), pos(0.51, 1.04));
        if let Ok(path) = path.build_for_frame() {
            g.paint_path(path, if airbrush { color.opacity(0.18) } else { color });
        }
    }
}

fn diagram(g: &mut Painter, b: Rect, p: &Palette) {
    // The labels have their own diagram coordinates.
    olo_kit::review::own_grid(g, b);
    let w = b.size.width;
    let h = b.size.height;
    let pos = |x: f32, y: f32| point(b.left() + w * x, b.top() + h * y);
    for (x, label, hue) in [(0.05, "A", Hue::Blue), (0.39, "B", Hue::Teal), (0.73, "C", Hue::Purple)] {
        let cell = Rect::from_corners(pos(x, 0.31), pos(x + 0.22, 0.69));
        let color = style::c(p.hue(hue));
        style::fill_rect(g, cell, color.opacity(0.18));
        style::frame_rect(g, cell, color);
        text(g, cell, label, style::Align::Center, true, style::c(p.document_text));
        if label == "A" && w > px(112.) && h > px(64.) {
            for corner in [cell.origin, cell.top_right(), cell.bottom_left(), cell.bottom_right()] {
                let grip = style::snap_centred(g, corner, 5., 5.);
                style::fill_rect(g, grip, style::c(p.document_background));
                style::frame_rect(g, grip, style::c(p.keyboard_navigation));
            }
        }
        if x < 0.7 {
            let ink = style::c(p.document_text);
            g.paint_segment(pos(x + 0.22, 0.5), pos(x + 0.34, 0.5), px(1.5), false, ink);
            for y in [0.46, 0.54] {
                g.paint_segment(pos(x + 0.31, y), pos(x + 0.34, 0.5), px(1.5), false, ink)
            }
        }
    }
}

fn trace(g: &mut Painter, b: Rect, lines: &[(&ExampleSeries, Hsla)], separate_scales: bool) {
    if b.size.height < px(m::TIGHT) || b.size.width < px(m::TIGHT) {
        return;
    }
    let ceiling = lines.iter().map(|(s, _)| s.ceiling).fold(1., f64::max);
    for (j, &(s, ink)) in lines.iter().enumerate() {
        let top = if separate_scales { s.graph_top } else { ceiling };
        let points = std::array::from_fn::<_, 61, _>(|i| (i as f64, (s.values[i] / top) as f32));
        charts::paint_trace(g, b, &points, 60., 60., ink, !separate_scales && j == 0);
    }
}

fn processes(g: &mut Painter, b: Rect, p: &Palette, count: usize) {
    let mut rows = vec![[tr("Processes").to_owned(), "CPU".to_owned(), tr("Memory").to_owned()]];
    for (name, cpu, mib) in olo_activity::EXAMPLE_PROCESSES.into_iter().take(count) {
        rows.push([name.to_owned(), style::percent(cpu, 0), olo_kit::files::format_size(mib << 20)]);
    }
    let cells = rows.iter().map(|line| line.each_ref().map(String::as_str)).collect::<Vec<_>>();
    let refs = cells.iter().map(|row| row.as_slice()).collect::<Vec<_>>();
    grid(g, b, p, &refs, false);
}

impl Scene {
    fn paint(&self, g: &mut Painter, b: Rect, p: &Palette) {
        let reading = matches!(self, Self::Reading(_, _, false, _, None));
        let ink = style::c(if reading { p.panel_text } else { p.document_text });
        let blue = style::c(p.hue(Hue::Blue));
        let row = m::LIST_ROW;
        let b = if reading {
            // Plain readings and the graph next to them start and end at
            // the same snapped edges. Keep the whole row for the text.
            let inner = well(g, b);
            Rect::from_corners(point(inner.left(), b.top()), point(inner.right(), b.bottom()))
        } else if matches!(self, Self::Login(_)) {
            b
        } else {
            // When translated actions wrap, a short tile may fit only the
            // heading. Skip the well too if it would frame an empty strip.
            if b.size.width.min(b.size.height) < px(m::LABEL_ROW) {
                return;
            }
            let b = style::inset(g, b, 1.);
            style::sunken(g, b, p, false);
            let b = style::inset(g, b, 2.);
            style::fill_rect(g, b, style::c(p.document_background));
            b
        };
        if b.size.width < px(8.) || b.size.height < px(8.) {
            return;
        }
        let left = style::Align::Left;
        let right = style::Align::Right;
        let center = style::Align::Center;
        match *self {
            Self::Drawing => diagram(g, b, p),
            Self::Painting(width, erase, airbrush) => picture(g, b, p, width, erase, airbrush),
            Self::Sheet(formulas) => tables::sheet(g, b, p, formulas),
            Self::Records(columns, compact) => data_grid(g, b, p, columns, compact),
            Self::Sql(lines, schema) => sql(g, b, p, lines, schema),
            Self::Processes(count) => processes(g, b, p, count),
            Self::Facts(ref card) => activity::facts(g, b, p, card),
            Self::Usage => grid(g, b, p, &[&[tr("Folders"), tr("Size")], &[tr("Pictures"), "42 GB"], &[tr("Music"), "30 GB"], &[tr("Documents"), "18 GB"], &[tr("Other"), "10 GB"]], false),
            Self::Comparison(ref preview) => preview.paint(g, b, p),
            Self::Vault { source, rex } => vault::entries(g, b, p, source, rex),
            Self::Console(header) => terminal::paint(g, b, p, header),
            Self::Wave(ruler, markers, stereo, scale) => {
                // Sound Recorder labels markers above the tracks and time below them.
                olo_kit::review::own_grid(g, b);
                let height = f32::from(b.size.height);
                let width = f32::from(b.size.width);
                let marker = width * (5. / 12.);
                let offset = if markers && height >= 168. {
                    let label = slice(slice(b, false, 0., m::CONTROL_HEIGHT), true, marker, width - marker);
                    text(g, label, tr("Welcome"), left, false, ink);
                    m::CONTROL_HEIGHT
                } else {
                    0.
                };
                let bottom = if ruler && height >= 80. {
                    let foot = slice(b, false, height - m::CONTROL_HEIGHT, m::CONTROL_HEIGHT);
                    text(g, foot, "00:00.000", left, false, ink);
                    if width >= 2. * (measure("00:12.000") + 2. * m::TIGHT) {
                        text(g, foot, "00:12.000", right, false, ink);
                    }
                    height - m::CONTROL_HEIGHT
                } else {
                    height
                };
                let n = if stereo && bottom - offset >= 86. { 2 } else { 1 };
                let step = (bottom - offset) / n as f32;
                // Match Sound Recorder. The waveform and marker are data,
                // so only the ruler, labels and controls take part in layout review.
                olo_kit::review::unrecorded(g, |g| {
                    for lane in 0..n {
                        let y = b.top() + px(offset + (lane as f32 + 0.5) * step);
                        for i in 1..((width * 0.5) as usize).min(2048) {
                            let t = i as f32 * 2. / width;
                            let x = b.left() + px(2. * i as f32);
                            let level = 0.04 + 0.44 * (t * 11.5).sin().abs() * (t * 107. + lane as f32).cos().abs();
                            let level = match scale {
                                WaveScale::Linear => level * 0.72,
                                WaveScale::Peak => level,
                                WaveScale::Quiet => (level * 0.48).sqrt(),
                            };
                            let height = px(level * step);
                            style::vline(g, x, y - height, y + height, blue);
                        }
                    }
                    if markers {
                        style::vline(g, b.left() + px(marker), b.top(), b.top() + px(bottom), style::c(p.hue(Hue::Orange)))
                    }
                });
            }
            Self::Specimen(ref preview) => preview.paint(g, b, p),
            Self::Folder(icons_only) => {
                let across = if icons_only { (f32::from(b.size.width) / 96.).floor().clamp(1., 4.) as usize } else { 1 };
                let pitch = if icons_only { row * 2. } else { row };
                for (i, s) in [tr("Pictures"), tr("Documents"), "A.txt", "B.png"].into_iter().enumerate() {
                    let y = pitch * (i / across) as f32;
                    if px(y + pitch) > b.size.height {
                        break;
                    }
                    let w = f32::from(b.size.width) / across as f32;
                    let slot = slice(slice(b, false, y, pitch), true, (i % across) as f32 * w, w);
                    let point = if icons_only { point(slot.center().x, slot.top() + px(10.)) } else { point(b.left() + px(11.), icon_middle(g, slot)) };
                    icons::paint(
                        g,
                        style::snap_centred(g, point, 16., 16.),
                        if i < 2 {
                            "folder"
                        } else if i == 2 {
                            "document"
                        } else {
                            "image"
                        },
                    );
                    if icons_only { text(g, slice(slot, false, row, row), s, center, false, ink) } else { text(g, slice(slot, true, 22., w - 22.), s, left, false, ink) }
                }
            }
            Self::CollectionGraph(ref keys) => {
                let lines = ExampleSeries::lines(p, keys);
                let value = lines.iter().map(|(s, _)| format!("{}: {}", tr(s.name), s.format(s.values[60]))).collect::<Vec<_>>().join(", ");
                describe(g, b, "Graph", tr("Graph"), Some(&value));
                let area = activity::Tile::graph().details(g, b, p, &lines, true);
                trace(g, area, &lines, true);
            }
            Self::Reading(title, ref value, plot, ref series, ref tile) => {
                let h = f32::from(b.size.height);
                let mut top = 0.;
                if h >= m::LABEL_ROW {
                    // Start the icon and caption on the same snapped edge.
                    // If even a sparkline cannot fit, center the heading.
                    let w = f32::from(b.size.width);
                    let line = if h < row + m::TIGHT { h } else { row };
                    let head = slice(b, false, 0., line);
                    describe(g, b, if plot { "Graph" } else { "Status" }, title, Some(value));
                    let value_width = f32::from(style::text_width(value.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))) + m::SPACING;
                    let title_width = f32::from(style::text_width(title, style::SMALL_SIZE, style::ui_font(FontWeight::BOLD)));
                    let show = w >= value_width + title_width + 8.;
                    let stacked = !show && h >= 3. * row && w >= value_width;
                    top = if stacked { 2. * row } else { line };
                    let offset = tile.as_ref().map_or(0., |t| t.icon(g, head, title_width + value_width, show));
                    text(g, slice(head, true, offset, (if show { w - value_width } else { w }) - offset), title, left, true, ink);
                    if show {
                        text(g, head, value, right, false, ink)
                    }
                    if stacked {
                        text(g, slice(head, false, row, row), value, left, false, ink)
                    }
                }
                if h > top && (plot || tile.is_some()) {
                    let mut area = slice(b, false, top, h - top);
                    let lines = ExampleSeries::lines(p, series);
                    if let Some(t) = tile {
                        area = t.details(g, area, p, &lines, plot);
                    }
                    if plot {
                        trace(g, area, &lines, false)
                    }
                }
            }
            Self::Disk => {
                let radius = b.size.height.min(b.size.width) * 0.42;
                let mut at = -std::f32::consts::FRAC_PI_2;
                for (share, hue) in [(0.42, Hue::Blue), (0.30, Hue::Teal), (0.18, Hue::Purple), (0.10, Hue::Orange)] {
                    let turn = share * std::f32::consts::TAU;
                    g.paint_sector(b.center(), radius * 0.46, radius, at, turn, style::c(p.hue(hue)));
                    at += turn;
                }
            }
            Self::Desktop => {
                picture(g, b, p, 1, false, false);
                // In a short tile only the wallpaper fits. Keep the inset
                // around the miniature window when its graph is visible.
                if b.size.height < px(2. * m::LIST_ROW) || b.size.width < px(2. * m::LIST_ROW) {
                    return;
                }
                let mut window = Rect::from_corners(point(b.left() + b.size.width * 0.18, b.top() + b.size.height * 0.14), point(b.left() + b.size.width * 0.78, b.top() + b.size.height * 0.73));
                style::fill_rect(g, window, style::c(p.panel_background));
                style::frame_rect(g, window, style::c(p.control_border));
                window = style::inset(g, window, 4.);
                if window.size.height >= px(12.) && window.size.width >= px(12.) {
                    trace(g, window, &ExampleSeries::lines(p, &["cpu"]), false)
                }
            }
            Self::Login(ref form) => form.paint(g, b, p),
        }
    }
}

pub(super) fn model(n: &Node, mode: Sample, shorten: bool, cx: &mut Cx<Window>) -> Option<Element> {
    if !visible(n) {
        return Some(div().hidden());
    }
    if n.kind == "CaptureCaption" {
        return Some(StringView::new(tr("Example")).dim(true).small(true).into_element());
    }
    if let Some(control) = olo_screenshot::CaptureParts::inactive(&n.kind, n.string("name"), "Example", shorten) {
        return Some(control);
    }

    // The open vault has its own window and title. Preview that window
    // without the terminal's navigator, even in a narrow or focused layout.
    let n = if n.kind == "TerminalLayout" { n.children.iter().take(32).find(|c| c.kind == "RexVault" && visible(c) && c.flag("preview")).unwrap_or(n) } else { n };
    let mut layout = Layout { root: n, provider: n.string("provider"), mode: n.string("mode"), remaining: 256 };
    let mut body = layout.piece(n, 0)?;
    let pages = vault::pages(n);
    let selected = pages.iter().position(|p| *p == olo_rex::vault_controls::Page::Entries);
    // Only a leading search field belongs in the page heading. Keep a
    // field placed elsewhere at the position chosen by the app.
    let search = if selected.is_some()
        && let Piece::Stack(false, rows) = &mut body
        && matches!(rows.first(), Some(Piece::Strip(items)) if matches!(items.as_slice(), [Mark::Entry(_)]))
    {
        Some(rows.remove(0))
    } else {
        None
    };
    let navigation = if mode == Sample::Interactive { activity::Navigation::take(n, &mut body) } else { None };
    let (body, section) = match navigation {
        Some(nav) => (None, Some(nav.build(n, body, cx))),
        None => (Some(body), None),
    };
    let title = match n.string("name") {
        _ if matches!(n.kind.as_str(), "VaultModel" | "RexVault") => label(n).to_owned(),
        name if !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control) => name.to_owned(),
        _ => label(n).to_owned(),
    };
    let example = tr("Example");
    let width = f32::from(cx.viewport_size().width);
    // Align Screenshot’s heading with the first control in the next column.
    let control_row = search.is_some() || n.kind == "CapturePreview";
    let key = style::key((&body, &search, &title, example, width.to_bits(), control_row));
    let name = title.clone();
    let picture = canvas(move |g, b| {
        let p = theme::palette();
        let h = f32::from(b.size.height);
        let w = f32::from(b.size.width);
        if h < m::LABEL_ROW || w < m::LABEL_ROW {
            return;
        }
        let mut bar = if control_row { m::CONTROL_HEIGHT } else { m::LIST_ROW }.min(h);
        // Activity and Tracker fill the window. Inset only the heading,
        // counting the space a panel already gave it and the 4 pt in text().
        // In a panel it lines up with the frames of the controls below it.
        let inset = |outside: f32| (m::WINDOW_INSET - outside.max(0.) - 4.).max(strips::EDGE);
        // Match the terminal prompt inside its snapped border at each scale.
        let left = if matches!(body, Some(Piece::Art(Scene::Console(_)))) {
            let pane = well(g, b);
            f32::from(pane.left() - b.left()) + terminal::padding(pane.size.width) - 4.
        } else {
            inset(f32::from(b.left()))
        };
        let right = inset(width - f32::from(b.right()));
        let heading = slice(slice(b, false, 0., bar), true, left, (w - left - right).max(0.));
        let reserve = f32::from(style::text_width(example, style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))) + m::SPACING;
        text(g, heading, example, style::Align::Right, false, style::secondary_text(&p));
        let mut room = f32::from(heading.size.width) - reserve;
        if let Some(field @ Piece::Strip(items)) = &search {
            let name = f32::from(style::text_width(title.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::BOLD))).ceil() + m::SPACING;
            let start = name + m::TIGHT;
            if room - start >= strips::width(items) {
                field.paint(g, slice(heading, true, start, room - start), &p);
                room = name;
            } else if h >= bar + m::CONTROL_HEIGHT {
                field.paint(g, slice(b, false, bar, m::CONTROL_HEIGHT), &p);
                bar += m::CONTROL_HEIGHT;
            }
        }
        if room >= m::LABEL_ROW {
            text(g, slice(heading, true, 0., room), &title, style::Align::Left, true, style::c(p.panel_text));
        }
        if h > bar
            && let Some(body) = &body
        {
            body.paint(g, slice(b, false, bar, h - bar), &p)
        }
    })
    .paint_key(key)
    .absolute()
    .inset_0();
    let mut item = div().relative().min_h_0().min_w_0().flex_1().overflow_hidden().agent("Image", name).agent_value(example).agent_clickable(false).child(picture);
    if let Some(section) = section {
        item = item.flex().flex_col().pt(px(m::LIST_ROW)).child(section);
    }
    // Rex's layout fills the window. Leave room for the example heading
    // below the menu and for the last caption or button above the frame.
    let mut dialog = vault::sharing_example(n);
    if let Some(selected) = selected.filter(|_| pages.len() > 1) {
        item = vault::navigation(&n.key, pages, selected, item, dialog.take(), cx);
    } else if matches!(n.kind.as_str(), "TerminalLayout" | "RexVault" | "VaultModel") {
        item = item.mx(px(m::SPACING)).mt(px(m::TIGHT));
        if dialog.is_none() {
            item = item.mb(px(m::SPACING));
        }
    }
    if let Some(dialog) = dialog {
        item = div().flex().flex_col().flex_1().min_h_0().min_w_0().child(item).child(dialog);
    }
    item.style().align_self = Some(olo_kit::AlignSelf::Stretch);
    Some(item)
}

#[cfg(test)]
mod tests {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, View as _, agent, lint, words::tr};
    use otalk_lang::{Inputs, compile};
    use std::sync::Arc;

    #[test]
    fn a_mixed_preview_shows_both_surfaces_without_live_tools_or_access() -> anyhow::Result<()> {
        let _lint = lint::Lint::new();
        let app = r#"app Sketchbook {
            state sketch = "brush"
            state display = "values"
            state both = true
            state showMonitor = false
            state old = false
            state page = "Overview"
            view {
                Panel(pad: 0) {
                    Toolbar {
                        Button("Grid", id: "grid", press: () => both = false)
                        Button("Readings", id: "readings", press: () => showMonitor = true)
                        Button("Previous", id: "previous", press: () => old = true)
                    }
                    if old {
                        ActivityBrowser(page, ["Graphs", "Memory", "Overview"], id: "older", change: chosen => page = chosen)
                    } else if showMonitor {
                        MonitorModel(page, ["Graphs", "Memory", "Overview"], id: "monitor") {
                            MonitorNavigation()
                            ResourceGraph(["net-rx", "net-tx"], height: 64)
                            ResourceGraph(["cpu"], height: 64)
                            ResourceValue("memory")
                        }
                    } else {
                        Row(grow: 1, gap: 12) {
                            if both {
                                DocumentModel(provider: "paint", mode: "{sketch}/5", id: "pad", name: "Sketch",
                                    grow: 1, change: tool => sketch = tool) { BitmapSurface() }
                            }
                            DocumentModel(provider: "tables", mode: display, id: "ledger", name: "Budget",
                                grow: 1, change: value => display = value) {
                                ToolStrip { ToolButton("save", "save-document") }
                                SheetGrid()
                            }
                        }
                    }
                }
            }
        }"#;
        let program = Arc::new(compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        let folder = tempfile::tempdir()?;
        let mut desktop = Desktop::new("olo.otalk-example", "Sketchbook", move || Ok(otalk_runtime::Runtime::new(program.clone())?))
            .preview()
            .size(480., 220.)
            .access(|| panic!("A preview requested access"), |_| panic!("A preview opened the permission panel"))
            .drafts(folder.path())
            .inspection(folder.path());
        desktop.isolate_preview();
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        let wait = |count| {
            lint::until_drawn(window, "the preview images", move |_, cx| {
                cx.agent_nodes().iter().filter(|n| n.role == "Image" && n.value.as_ref().is_some_and(|v| v.as_str() == tr("Example"))).count() == count
            })
        };
        wait(2);
        let images = || lint::drawn(window, |cx| agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Image").collect::<Vec<_>>());
        let panels = images();
        assert_eq!(panels[0].name.as_deref(), Some("Sketch"));
        assert_eq!(panels[1].name.as_deref(), Some("Budget"));
        assert!(panels[0].x + panels[0].width <= panels[1].x);
        assert!(panels.iter().all(|p| p.width > 120. && p.height > 80. && !p.clickable));
        lint::drawn(window, |cx| {
            cx.update_main_view(|w: &mut super::Window, cx| {
                assert!(w.controls.platform.state(cx).is_null());
                assert!(!w.controls.platform.command("save", cx));
                assert!(w.command("otalk:grid", cx));
            })
            .unwrap()
        });
        wait(1);
        let grid = images();
        assert_eq!(grid[0].name.as_deref(), Some("Budget"));
        assert!(grid[0].width > panels[1].width);
        lint::drawn(window, |cx| {
            assert!(cx.update_main_view(|w: &mut super::Window, cx| w.command("otalk:readings", cx)).unwrap());
        });
        lint::until_drawn(window, "the monitor illustration", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Image" && n.name.as_ref().is_some_and(|v| v.as_str() == tr("Activity"))));
        let (width, ink) = lint::drawn(window, |cx| (f32::from(cx.viewport_size().width), olo_kit::review::drawn_text(cx)));
        let title = ink.iter().find(|t| t.label == tr("Activity")).unwrap();
        let example = ink.iter().find(|t| t.label == tr("Example")).unwrap();
        assert!(title.rect.left() >= super::m::WINDOW_INSET - 1. && width - example.rect.right() >= super::m::WINDOW_INSET - 1.);
        let sections = lint::drawn(window, |cx| agent::tree(cx).nodes.into_iter().filter(|n| matches!(n.role.as_str(), "Graph" | "Status")).collect::<Vec<_>>());
        // Graphs and values share one page margin, including when the
        // surrounding app has no panel padding of its own.
        for section in &sections {
            let margin = width - (section.x + section.width);
            assert!((olo_kit::widgets::dashboard::GAP - 0.5..=super::m::WINDOW_INSET).contains(&margin), "{section:?}");
        }
        let labels = sections.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>();
        assert_eq!(labels, [tr("Network receive"), tr("CPU"), tr("Memory")]);
        let incoming = olo_activity::example_series("net-rx").unwrap();
        assert_eq!(sections[0].value.as_deref(), Some(incoming.format(incoming.values[60]).as_str()));
        assert!(sections.windows(2).all(|w| w[0].y + w[0].height <= w[1].y));
        assert!(sections.iter().all(|n| !n.clickable && n.value.is_some() && n.height >= super::m::LABEL_ROW));
        let pages = || lint::drawn(window, |cx| agent::tree(cx).nodes.into_iter().filter(|n| n.role == "ListItem").take(3).map(|n| (n.name, n.selected, n.clickable)).collect::<Vec<_>>());
        let expected = vec![(Some(tr("Graphs").to_owned()), Some(false), false), (Some(tr("Memory").to_owned()), Some(false), false), (Some(tr("Overview").to_owned()), Some(true), false)];
        assert_eq!(pages(), expected);
        lint::drawn(window, |cx| {
            assert!(cx.update_main_view(|w: &mut super::Window, cx| w.command("otalk:previous", cx)).unwrap());
        });
        lint::until_drawn(window, "the earlier six Activity cards", |_, cx| cx.agent_nodes().iter().filter(|n| n.role == "Graph").count() == 6);
        assert_eq!(pages(), expected);
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);
        window.close();
        Ok(())
    }
}

#[cfg(test)]
mod example_tests;
