//! Draw's example selects the blue rectangle A on a 960 × 600 pt page.
use super::*;

const SIZE: &str = "211 × 228";

pub(super) fn mark(n: &Node, mode: &str) -> Option<Mark> {
    Some(match n.kind.as_str() {
        "VectorTool" => {
            let (key, label, selected) = olo_draw::palette_tool(n.string("tool"), mode)?;
            Mark::VectorTool(key, tr(label), selected)
        }
        "VectorStroke" => Mark::Action(tr("Blue")),
        "VectorFill" => Mark::Action(tr("Filled")),
        "VectorZoom" => Mark::Action(tr("Fit Page")),
        "VectorDimensions" => Mark::Text(format!("{}   {SIZE}", tr("Rectangle"))),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, mode: &str) -> Option<Detail> {
    Some(match n.kind.as_str() {
        "VectorGeometry" => Detail::Value(tr("Rectangle"), SIZE.into()),
        "VectorType" => Detail::Value(tr("Text"), "18 pt".into()),
        "VectorColors" => Detail::Value(tr("Appearance"), tr("Blue").into()),
        "VectorEffects" => Detail::Value(tr("Line Width"), "3 pt".into()),
        "VectorLayers" => Detail::Value(tr("Layer"), "1".into()),
        "VectorLayerOrder" => Detail::Action(tr("Add Layer")),
        "VectorObjects" => Detail::Value(tr("Objects"), "5".into()),
        "ArtboardSize" => Detail::Value(tr("Artboard"), "960 × 600 pt".into()),
        "ArtboardOrder" => Detail::Action(tr("Add Page")),
        "ArtboardGuides" => Detail::Toggle(tr("Show rulers"), olo_draw::palette_tool("guides", mode)?.2),
        "VectorHistory" => Detail::Label(tr("Start")),
        "VectorSymbols" => {
            let (section, symbol) = match n.string("collection") {
                "flowchart" => ("Flowchart", "Decision"),
                "network" => ("Network", "Router"),
                "architecture" => ("Architecture", "Database"),
                _ => return None,
            };
            Detail::Value(tr(section), tr(symbol).into())
        }
        "VectorTemplate" => Detail::Action(tr(match n.string("preset") {
            "approval" => "Approval Flow",
            "office" => "Office Network",
            "web" => "Web Application",
            "mountain" => "Mountain Lake",
            "flower" => "Flower Study",
            _ => return None,
        })),
        _ => return None,
    })
}
