//! A two-layer example using the same tools and palette as Paint.

use super::*;

pub(super) fn mark(n: &Node, mode: &str) -> Option<Mark> {
    Some(match n.kind.as_str() {
        "BitmapTool" => {
            let (key, label) = olo_paint::tool_name(n.string("tool"))?;
            Mark::BitmapTool(key, tr(label), mode.split_once('/').is_some_and(|(selected, _)| selected == key))
        }
        "BitmapInkMenu" => Mark::Field("#224EA2".into()),
        "BitmapDimensions" => Mark::Text(tr("640 × 400 px").into()),
        "BitmapZoom" => Mark::Field(tr("Fit").into()),
        "BitmapAction" => Mark::Action(match n.string("command") {
            "paint-new" => tr("640 × 400 px"),
            "paint-open" => tr("Open…"),
            "paint-save" => tr("Save"),
            "paint-export" => tr("Export Image…"),
            "paint-undo" => tr("Undo"),
            "paint-redo" => tr("Redo"),
            "paint-cut" => tr("Cut"),
            "paint-copy" => tr("Copy"),
            "paint-copy-merged" => tr("Copy Merged"),
            "paint-paste" => tr("Paste"),
            "paint-add" => tr("Add Layer"),
            "paint-duplicate" => tr("Duplicate Layer"),
            "paint-remove" => tr("Remove Layer"),
            "paint-edit-text" => tr("Edit Text…"),
            "paint-grid" => tr("Pixel Grid"),
            "paint-inspector" => tr("Inspector"),
            "paint-fit" => tr("Fit"),
            "paint-actual" => "100%",
            "paint-page-4" => tr("History"),
            "paint-page-5" => tr("Navigator"),
            _ => return None,
        }),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, mode: &str) -> Option<Detail> {
    Some(match n.kind.as_str() {
        // In the editor a menu picks this page. Its Layers heading already
        // names it in the sample, even when the color swatches fold away.
        "BitmapPanel" if n.string("section") == "layers" && n.children.iter().take(256).any(|part| part.kind == "LayerHeading" && visible(part)) => return None,
        "BitmapPanel" => Detail::Heading(tr(olo_paint::panel_title(n.string("section"))?)),
        "BitmapSwatches" => {
            let rows = match n.props.get("rows").map(|value| value.as_f64()) {
                None => 2,
                Some(Some(rows)) if rows.fract() == 0. && (1.0..=4.0).contains(&rows) => rows as u8,
                _ => return None,
            };
            Detail::Group(vec![Detail::Heading(tr("Color")), Detail::Swatches(rows)])
        }
        "LayerHeading" => Detail::LayerHeading,
        "LayerList" => Detail::Group(vec![Detail::Value(tr("Layer"), "1   ·   100%".into()), Detail::Value(olo_kit::words::tr_keyed("Paint Background", "Background"), "100%".into())]),
        "LayerBlend" => Detail::Value(tr("Blend Mode"), tr("Normal").into()),
        "LayerOpacity" => Detail::Value(tr("Opacity"), "100%".into()),
        "LayerVisibility" => Detail::Toggle(tr("Visible"), true),
        "LayerAlpha" => Detail::Toggle(tr("Lock Alpha"), false),
        "LayerMask" => Detail::Action(tr("Add Mask")),
        "LayerOrder" => Detail::Row(vec![Mark::Action(tr("Up")), Mark::Action(tr("Down"))]),
        "LayerText" if mode.starts_with("text/") => Detail::Action(tr("Edit Text…")),
        "BrushHardness" => Detail::Value(tr("Hardness"), "100%".into()),
        "BrushSpacing" => Detail::Value(tr("Spacing"), "15%".into()),
        "BrushOpacity" => Detail::Value(tr("Opacity"), "100%".into()),
        "BrushSmoothing" => Detail::Value(tr("Smoothing"), "0%".into()),
        "BrushPressure" => Detail::Toggle(tr("Tablet pressure"), true),
        "ColorTolerance" => Detail::Value(tr("Tolerance"), "24".into()),
        "CloneSource" => Detail::Action(tr("Reset Clone Source")),
        "BitmapInks" => Detail::Value(tr("Swap"), "#224EA2 ⇄ #FFFFFF".into()),
        "HueWheel" => Detail::Label(tr("Color wheel")),
        "InkChannel" => match n.string("channel") {
            "hue" => Detail::Value(tr("Hue"), "219".into()),
            "saturation" => Detail::Value(tr("Saturation"), "79".into()),
            "value" => Detail::Value(tr("Value"), "64".into()),
            _ => return None,
        },
        "InkPalette" => Detail::Swatches(2),
        "RecentInks" => Detail::Value(tr("Recent"), "#224EA2   #F36924".into()),
        "InkRamps" => Detail::Value(tr("Color"), "RGB 34  78  162".into()),
        "BitmapFilter" => Detail::Value(tr("Adjustment"), tr("Curves").into()),
        "FilterCurve" => Detail::Value(tr("Curves"), "0   58   128   200   255".into()),
        "FilterSettings" => Detail::Value(tr("Midtones"), "128".into()),
        "ApplyFilter" => Detail::Action(tr("Apply")),
        "BitmapHistory" => Detail::Value(tr("Original"), tr("Brush").into()),
        "BitmapNavigator" => Detail::Value(tr("Zoom"), tr("Fit").into()),
        "BitmapDimensions" => Detail::Label(tr("640 × 400 px")),
        "BitmapAction" => {
            let Mark::Action(caption) = mark(n, mode)? else { return None };
            Detail::Action(caption)
        }
        _ => return None,
    })
}
