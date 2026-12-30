//! The two folders share a text file and a picture. The example opens a
//! pair from this list, with one unresolved conflict in the merge view.
use super::*;

fn images(mode: &str) -> bool {
    matches!(mode, "images" | "reveal" | "overlay" | "blink" | "difference")
}

pub(super) fn mark(n: &Node, mode: &str) -> Option<Mark> {
    let (left, right) = match mode {
        "files" | "edit" | "unified" | "merge" => ("A/Notes.txt", "B/Notes.txt"),
        "folders" => ("A", "B"),
        _ if images(mode) => ("A/Map.png", "B/Map.png"),
        _ => return None,
    };
    Some(match n.kind.as_str() {
        "FolderReturn" if mode != "folders" => Mark::Action(tr("Folders")),
        "ComparisonSource" => Mark::Field(match n.string("side") {
            "left" => format!("{}  {left}", tr("Left…")),
            "right" => format!("{}  {right}", tr("Right…")),
            "base" if mode == "merge" => format!("{}  Base.txt", tr("Common ancestor")),
            _ => return None,
        }),
        "SwapSources" => Mark::Action(tr("Swap Sides")),
        "ComparisonStatus" => Mark::Text(match mode {
            "folders" => olo_kit::tr!("{} of {} differ", 2, 3),
            "merge" => format!("{} · Base.txt", tr("Common ancestor")),
            _ if images(mode) => olo_kit::tr!("{} pixels differ", 64),
            _ => olo_kit::tr!("Change {} of {}", 1, 1),
        }),
        "ChangeNavigation" if mode != "folders" => Mark::Text(format!("{}   {}", tr("Previous"), tr("Next"))),
        "MergeProgress" if mode == "merge" => Mark::Text(olo_kit::tr!("Conflict {} of {} · {} unresolved", 1, 1, 1)),
        // SaveMergeResult replaces these choices only after the last conflict.
        "MergeChoice" if mode == "merge" => Mark::Action(match n.string("choice") {
            "left" => tr("Left"),
            "right" => tr("Right"),
            "both" => tr("Both"),
            "base" => tr("Base"),
            _ => return None,
        }),
        "FolderDifferenceFilter" if mode == "folders" => Mark::Text(format!("☐ {}", tr("Differences only"))),
        "InspectEntry" if mode == "folders" => Mark::Action(tr("Inspect")),
        "ImageMix" if matches!(mode, "reveal" | "overlay") => Mark::Text(format!("{} 50%", if mode == "reveal" { tr("Reveal") } else { tr("Opacity") })),
        "ImageZoom" if images(mode) => Mark::Text(format!("−   {}   +", tr("Fit"))),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, mode: &str) -> Option<Detail> {
    let files = matches!(mode, "files" | "edit" | "unified" | "merge");
    let folders = mode == "folders";
    if !files && !folders && !images(mode) {
        return None;
    }
    Some(match n.kind.as_str() {
        "ComparisonOptions" => Detail::Heading(tr("Options")),
        "ComparisonHistory" if files => Detail::Value(tr("History"), tr("Start").into()),
        "ComparisonSetting" => {
            let (name, on) = match n.string("option") {
                "automatic" => (tr("Refresh automatically"), true),
                "changes-only" if folders => (tr("Differences only"), false),
                _ if !files => return None,
                "ignore-spaces" => (tr("Whitespace"), false),
                "ignore-case" => (tr("Letter case"), false),
                "ignore-endings" => (tr("Line endings"), false),
                "words" => (tr("Highlight whole words"), false),
                "syntax" => (tr("Syntax highlighting"), true),
                "numbers" => (tr("Show line numbers"), true),
                "sync-scroll" => (tr("Synchronize scrolling"), true),
                "fold" => (tr("Fold Unchanged Lines"), false),
                _ => return None,
            };
            Detail::Toggle(name, on)
        }
        "ComparisonSource" if n.string("side") == "base" && mode == "merge" => Detail::Value(tr("Common ancestor"), "Base.txt".into()),
        "ComparisonPattern" => match n.string("kind") {
            "ignore" if files => Detail::Value(tr("Ignore pattern"), tr("Regular expression").into()),
            "include" if folders => Detail::Value(tr("Include names"), "*.png; *.txt".into()),
            "exclude" if folders => Detail::Value(tr("Exclude files and folders"), ".git".into()),
            _ => return None,
        },
        "ApplyPatterns" if files => Detail::Action(tr("Apply Pattern")),
        "ApplyPatterns" if folders => Detail::Action(tr("Apply Filters")),
        "FolderCopyPreview" if folders => Detail::Action(match n.string("side") {
            "right" => tr("Preview Left to Right…"),
            "left" => tr("Preview Right to Left…"),
            _ => return None,
        }),
        "GitRevisions" => Detail::Heading(tr("Git")),
        "GitFile" => Detail::Action(tr("Choose Git File…")),
        "GitRevision" => match n.string("side") {
            "left" => Detail::Value(tr("Left revision"), "HEAD".into()),
            "right" => Detail::Value(tr("Right revision"), tr("Working tree").into()),
            _ => return None,
        },
        "GitCompare" => Detail::Action(tr("Compare")),
        "GitMergeBase" if files => Detail::Action(tr("Merge from Git Base")),
        "ImageThreshold" if images(mode) => Detail::Value(tr("Threshold"), "0".into()),
        "ImageRegions" if images(mode) => Detail::Value(tr("Changed regions"), "1".into()),
        "PixelInspector" if images(mode) => Detail::Value(tr("Pixel"), "(24, 16)".into()),
        _ => return None,
    })
}

#[derive(Hash)]
pub(super) enum Preview {
    Paired,
    Unified,
    Left,
    Right,
    Merge,
    Folders,
    PairImages,
    LeftImage,
    RightImage,
    Reveal,
    Overlay,
    Blink,
    Difference,
}

pub(super) fn scene(n: &Node, mode: &str) -> Option<Preview> {
    use Preview::*;
    Some(match (n.kind.as_str(), mode, n.string("side")) {
        ("ComparisonView" | "DiffLines", "files", _) | ("ComparisonView", "edit", _) => Paired,
        ("ComparisonView" | "DiffLines", "unified", _) => Unified,
        ("DiffEditor", "edit" | "merge", "left") => Left,
        ("DiffEditor", "edit" | "merge", "right") => Right,
        ("DiffEditor", "merge", "result") | ("ComparisonView", "merge", _) => Merge,
        ("ComparisonView" | "FolderEntries", "folders", _) => Folders,
        ("ComparisonView", "images", _) => PairImages,
        ("ComparedImage", "images", "left") => LeftImage,
        ("ComparedImage", "images", "right") => RightImage,
        ("ComparisonView", _, _) | ("ComparedImage", _, "both") => match mode {
            "reveal" => Reveal,
            "overlay" => Overlay,
            "blink" => Blink,
            "difference" => Difference,
            _ => return None,
        },
        _ => return None,
    })
}

fn lines(g: &mut Painter, b: Rect, p: &Palette, title: Option<&str>, rows: &[(&str, Option<olo_kit::palette::Rgba>)]) {
    olo_kit::review::own_grid(g, b);
    let height = f32::from(b.size.height);
    let count = (rows.len() + usize::from(title.is_some())).max(1);
    let pitch = (height / count as f32).floor().clamp(m::LABEL_ROW, m::LIST_ROW);
    let mut slots = (0..(height / pitch) as usize).map(|i| slice(b, false, i as f32 * pitch, pitch));
    if let Some(name) = title
        && let Some(head) = slots.next()
    {
        style::fill_rect(g, head, style::c(p.panel_background));
        text(g, head, name, style::Align::Left, true, style::c(p.panel_text));
        describe(g, head, "ColumnHeader", name, None);
    }
    let font = style::mono_font(FontWeight::NORMAL);
    for (&(value, tint), band) in rows.iter().zip(slots) {
        if let Some(accent) = tint {
            style::fill_rect(g, band, style::c(olo_kit::palette::mix(p.document_background, accent, 0.12)));
        }
        style::label_fit(g, band.left() + px(4.), band.center().y, style::Align::Left, value.to_owned(), style::SMALL_SIZE, font.clone(), style::c(p.document_text), band.size.width - px(8.));
        describe(g, band, "Label", value, None);
    }
}

impl Preview {
    pub(super) fn paint(&self, g: &mut Painter, b: Rect, p: &Palette) {
        if b.size.width < px(16.) || b.size.height < px(8.) {
            return;
        }
        let (old, new) = (Some(p.failure), Some(p.success));
        let first = ("1   128", None);
        let last = ("3   1024", None);
        match self {
            Self::Paired | Self::PairImages => {
                let half = f32::from(b.size.width) * 0.5;
                let left = slice(b, true, 0., half);
                let right = slice(b, true, half, half);
                if matches!(self, Self::PairImages) {
                    Self::LeftImage.paint(g, left, p);
                    Self::RightImage.paint(g, right, p);
                } else {
                    lines(g, left, p, Some(tr("Left")), &[first, ("2 − 256", old), last]);
                    lines(g, right, p, Some(tr("Right")), &[first, ("2 + 512", new), last]);
                }
                style::vline(g, right.left(), b.top(), b.bottom(), style::c(p.control_border));
            }
            Self::Unified => lines(g, b, p, Some(tr("Unified Diff")), &[first, ("2 − 256", old), ("2 + 512", new), last]),
            Self::Left => lines(g, b, p, None, &[first, ("2   256", old), last]),
            Self::Right => lines(g, b, p, None, &[first, ("2   512", new), last]),
            Self::Merge => {
                let result: &[(&str, _)] = &[
                    first,
                    (&format!("2   <<<<<<< {}", tr("Left")), old),
                    ("3   256", old),
                    (&format!("4   ||||||| {}", tr("Base")), None),
                    ("5   384", None),
                    ("6   =======", None),
                    ("7   512", new),
                    (&format!("8   >>>>>>> {}", tr("Right")), new),
                    ("9   1024", None),
                ];
                // Keep the changed lines in view before the surrounding context.
                let visible = (f32::from(b.size.height) / m::LABEL_ROW) as usize;
                let start = result.len().saturating_sub(visible) / 2;
                lines(g, b, p, None, &result[start..(start + visible).min(result.len())]);
            }
            Self::Folders => {
                let count = if b.size.width >= px(510.) { 4 } else { 2 };
                let [left, right, note, same] = [1240, 1320, 13, 74].map(olo_kit::files::format_size);
                grid(
                    g,
                    b,
                    p,
                    &[
                        &[tr("Path"), tr("Status"), tr("Left size"), tr("Right size")][..count],
                        &["Map.png", tr("Changed"), &left, &right][..count],
                        &["Notes.txt", tr("Changed"), &note, &note][..count],
                        &["Readme.txt", tr("Same"), &same, &same][..count],
                    ],
                    false,
                );
            }
            _ => self.image(g, b, p),
        }
    }

    fn image(&self, g: &mut Painter, mut b: Rect, p: &Palette) {
        if b.size.height >= px(95.) {
            let title = match self {
                Self::Difference => tr("White marks changed pixels."),
                Self::Blink => tr("Left image"),
                _ => "48 × 32",
            };
            text(g, slice(b, false, 0., m::LIST_ROW), title, style::Align::Center, false, style::secondary_on(p, p.document_background));
            b = slice(b, false, m::LIST_ROW, f32::from(b.size.height) - m::LIST_ROW);
        }
        let scale = (f32::from(b.size.height) / 32.).min(f32::from(b.size.width) / 48.);
        let frame = style::snap_centred(g, b.center(), 48. * scale, 32. * scale);
        // One eight-pixel square changes color between the two pictures.
        let patch = style::snap_centred(g, frame.center(), 8. * scale, 8. * scale);
        if matches!(self, Self::Difference) {
            style::fill_rect(g, frame, style::c([0, 0, 0, 255]));
            style::fill_rect(g, patch, style::c([255; 4]));
            return;
        }
        picture(g, frame, p, 1, false, false);
        let (left, right) = (p.hue(Hue::Orange), p.hue(Hue::Purple));
        if matches!(self, Self::Reveal) {
            let half = f32::from(patch.size.width) * 0.5;
            style::fill_rect(g, slice(patch, true, 0., half), style::c(left));
            style::fill_rect(g, slice(patch, true, half, half), style::c(right));
            style::vline(g, frame.center().x, frame.top(), frame.bottom(), style::c(p.selection_edge()));
        } else {
            let color = match self {
                Self::RightImage => right,
                Self::Overlay => olo_kit::palette::mix(left, right, 0.5),
                _ => left,
            };
            style::fill_rect(g, patch, style::c(color));
        }
    }
}
