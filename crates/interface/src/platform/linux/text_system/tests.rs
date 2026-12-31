use super::*;
use std::{
    sync::{Mutex, mpsc},
    time::Duration,
};

#[path = "../../../../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

fn font_catalog(fonts: Vec<Vec<u8>>) -> OloTextSystem {
    let system = OloTextSystem::new();
    {
        let mut state = system.0.write();
        state.own = Arc::new(fontdb::Database::new());
        state.system = Some(Arc::new(fontdb::Database::new()));
    }
    system.add_fonts(fonts.into_iter().map(Cow::Owned).collect()).unwrap();
    system
}

const FONT_HANG_GUARD: Duration = Duration::from_secs(75);

// fontdb inspects the bytes at registration too. Hold only the
// next read, when the other window asks for this face.
struct HeldFont {
    bytes: Vec<u8>,
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}
impl AsRef<[u8]> for HeldFont {
    fn as_ref(&self) -> &[u8] {
        let gate = self.gate.lock().unwrap().take();
        if let Some((started, release)) = gate {
            started.send(()).unwrap();
            release.recv_timeout(FONT_HANG_GUARD).expect("hang guard waiting for the first window to draw");
        }
        &self.bytes
    }
}

#[test]
fn an_open_window_can_draw_while_another_face_is_loading() {
    let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let system = font_catalog(vec![bytes]);
    let ui = system.font_id(&crate::font("Noto Sans")).unwrap();
    let line = || system.layout_line("Now", px(13.0), &[FontRun { len: 3, font_id: ui, size: None }]);
    let width = line().width;
    assert!(width > px(0.0));

    let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let held = Arc::new(HeldFont { bytes, gate: Mutex::new(None) });
    Arc::make_mut(&mut system.0.write().own).load_font_source(fontdb::Source::Binary(held.clone()));
    let (started, reading) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *held.gate.lock().unwrap() = Some((started, resume));
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut font = crate::font("Noto Sans Mono");
            font.face_style = Some("Medium".into());
            system.font_id(&font).unwrap()
        });
        reading.recv_timeout(FONT_HANG_GUARD).expect("hang guard waiting for the font read");
        assert_eq!(line().width, width);
        release.send(()).unwrap();
        assert_ne!(worker.join().unwrap(), ui);
    });
}

/// Like the Emoji Picker without a color font, lay out each symbol in
/// its own cell. A font that lacks them should be read once for the grid.
#[test]
fn missing_symbols_share_a_single_search_of_the_system_fonts() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountedFont(Vec<u8>, AtomicUsize);
    impl AsRef<[u8]> for CountedFont {
        fn as_ref(&self) -> &[u8] {
            self.1.fetch_add(1, Ordering::Relaxed);
            &self.0
        }
    }

    // The system's copy of Sora lacks Greek too. Only the next face
    // supplies beta. Neither can draw the pictures.
    let sora = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/Sora[wght].ttf")).unwrap();
    let platform = font_catalog(vec![sora.clone()]);
    let counted = Arc::new(CountedFont(sora, AtomicUsize::new(0)));
    let mut db = fontdb::Database::new();
    db.load_font_source(fontdb::Source::Binary(counted.clone()));
    db.load_font_data(std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap());
    platform.0.write().system = Some(Arc::new(db));
    let system = crate::TextSystem::new(Arc::new(platform));
    let font = crate::font("Sora");
    let primary = system.resolve_font(&font);
    let cells = ['A', 'β', '🦆', '🦩', '🌿', '🎉', '😊'];
    counted.1.store(0, Ordering::Relaxed);
    system.preload_fallbacks(&font, &cells);
    for ch in cells {
        let text = ch.to_string();
        let run = crate::TextRun { len: text.len(), font: font.clone(), color: Default::default(), background_color: None, underline: None, strikethrough: None, size: None };
        let line = system.layout_line_now(&text, px(24.0), &[run]);
        let face = line.runs[0].font_id;
        assert_eq!(face, if ch == 'β' { system.resolve_font(&crate::font("Noto Sans")) } else { primary });
        assert_eq!(system.glyph_for_char(face, ch).is_some(), matches!(ch, 'A' | 'β'));
    }
    assert_eq!(counted.1.load(Ordering::Relaxed), 1);
}

#[test]
fn monospaced_catalog_excludes_proportional_faces() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let proportional = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let system = font_catalog(vec![mono, proportional]);
    assert_eq!(system.monospaced_font_names(), ["Noto Sans Mono"]);
    assert!(system.monospaced_font_styles("Noto Sans").unwrap().styles.is_empty(), "a saved proportional family must not reach Terminal");
    assert!(system.monospaced_font_styles("Gone").unwrap().styles.is_empty());
}

fn private_font_folder(test: &str) -> Option<std::path::PathBuf> {
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_FONTS_INSTALLED", test, args: &["--exact", test, "--test-threads=1"] };
    let fonts = |home: &std::path::Path| home.join("fonts");
    if !invocation.is_child() {
        let home = test_dir::new("fonts-installed-");
        std::fs::create_dir(fonts(home.path())).unwrap();
        let config = home.path().join("fonts.conf");
        std::fs::write(&config, format!("<?xml version=\"1.0\"?><fontconfig><dir>{}</dir></fontconfig>", fonts(home.path()).display())).unwrap();
        let ran = invocation.prepare(&mut std::process::Command::new(std::env::current_exe().unwrap())).env("FONTCONFIG_FILE", config).env("HOME", home.path()).output().unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(ran.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&ran.stderr));
        return None;
    }

    Some(fonts(&std::path::PathBuf::from(std::env::var_os("HOME").unwrap())))
}

#[test]
fn a_late_miss_cannot_hide_a_newly_installed_glyph() {
    let Some(fonts) = private_font_folder("platform::linux::text_system::tests::a_late_miss_cannot_hide_a_newly_installed_glyph") else { return };
    let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/Sora[wght].ttf")).unwrap();
    let system = font_catalog(vec![bytes.clone()]);
    let held = Arc::new(HeldFont { bytes, gate: Mutex::new(None) });
    let mut db = fontdb::Database::new();
    db.load_font_source(fontdb::Source::Binary(held.clone()));
    system.0.write().system = Some(Arc::new(db));
    let ui = system.font_id(&crate::font("Sora")).unwrap();
    let beta = || system.layout_line("β", px(13.0), &[FontRun { len: "β".len(), font_id: ui, size: None }]).runs[0].font_id;
    let (started, reading) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *held.gate.lock().unwrap() = Some((started, resume));
    std::thread::scope(|scope| {
        let worker = scope.spawn(beta);
        reading.recv_timeout(FONT_HANG_GUARD).expect("hang guard waiting for the fallback search");
        // Terminal asks for a newly installed family while another
        // window is still searching the old catalog for beta.
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf"), fonts.join("new.ttf")).unwrap();
        let family = system.monospaced_font_styles("Noto Sans Mono").unwrap();
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(!family.styles.is_empty());
    });
    assert_eq!(beta(), system.font_id(&crate::font("Noto Sans Mono")).unwrap());
}

/// Terminal asks for the family chosen in Preferences each time the choice
/// changes. The program that asks has fontconfig's folder to itself.
#[test]
fn a_font_installed_while_the_program_runs_is_found() {
    let Some(fonts) = private_font_folder("platform::linux::text_system::tests::a_font_installed_while_the_program_runs_is_found") else { return };
    // Olo's own fixed-width face, under a name no computer has.
    let install = |name: &str| {
        let renamed = |from: &str, to: &str, data: &mut [u8]| {
            let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<_>>();
            for (from, to) in [(from.as_bytes().to_vec(), to.as_bytes().to_vec()), (utf16(from), utf16(to))] {
                for at in 0..=data.len() - from.len() {
                    if data[at..].starts_with(&from) {
                        data[at..at + to.len()].copy_from_slice(&to);
                    }
                }
            }
        };
        let mut data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
        assert_eq!(name.len(), "Noto Sans Mono".len(), "renamed in place");
        renamed("Noto Sans Mono", name, &mut data);
        std::fs::write(fonts.join(format!("{name}.ttf")), data).unwrap();
    };
    let system = OloTextSystem::new();
    let face = |family: &str| {
        let styles = system.monospaced_font_styles(family).unwrap();
        system.font_id(&styles.select("Bold", crate::FontWeight::NORMAL).unwrap().normal.font(family.to_owned())).unwrap()
    };
    install("Olo Test First");
    let first = face("Olo Test First");
    assert!(system.monospaced_font_styles("Olo Test Later").unwrap().styles.is_empty());

    install("Olo Test Later");
    let later = face("Olo Test Later");
    let family = |id: FontId| {
        let state = system.0.read();
        state.sources[state.instances[id.0].source].family.clone()
    };
    assert_eq!((family(first), family(later)), ("Olo Test First".into(), "Olo Test Later".into()));
    // The text drawn in the first keeps its face.
    assert_eq!(face("Olo Test First"), first);
    let names = system.all_font_names();
    assert_eq!(names.iter().filter(|name| name.starts_with("Olo Test")).collect::<Vec<_>>(), ["Olo Test First", "Olo Test Later"]);
}

// Limit each search to the records declared in the bundled font.
fn table_record<'a>(data: &'a mut [u8], tag: &[u8; 4]) -> &'a mut [u8; 16] {
    let count = u16::from_be_bytes([data[4], data[5]]) as usize;
    data[12..].as_chunks_mut::<16>().0[..count].iter_mut().find(|record| &record[..4] == tag).unwrap()
}

fn table_offset(data: &mut [u8], tag: &[u8; 4]) -> usize {
    u32::from_be_bytes(table_record(data, tag)[8..12].try_into().unwrap()) as usize
}

fn name_records(data: &mut [u8]) -> &mut [[u8; 12]] {
    let name = table_offset(data, b"name");
    let count = u16::from_be_bytes([data[name + 2], data[name + 3]]) as usize;
    &mut data[name + 6..].as_chunks_mut::<12>().0[..count]
}

#[test]
fn monospaced_catalog_checks_widths_despite_a_fixed_pitch_flag() {
    let mut data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let post = table_offset(&mut data, b"post");
    data[post + 12..post + 16].copy_from_slice(&1u32.to_be_bytes());
    let system = font_catalog(vec![data]);
    assert!(system.monospaced_font_names().is_empty(), "a proportional face must not qualify by its post flag alone");
}

#[test]
fn a_missing_family_respects_the_explicit_stack_without_changing_ui_text() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let sans = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let fonts = crate::TextSystem::new(Arc::new(font_catalog(vec![mono, sans])));
    let fixed = fonts.resolve_font(&crate::font("Noto Sans Mono"));
    let ui = fonts.resolve_font(&crate::font("Noto Sans"));
    assert_ne!(fixed, ui);

    // Resolve the same missing name with both policies on one font cache.
    let ordinary = crate::font("Unavailable Studio Family");
    assert_eq!(fonts.resolve_font(&ordinary), ui);
    let mut terminal = ordinary.clone();
    terminal.fallbacks = Some(crate::FontFallbacks::from_fonts(vec!["Noto Sans Mono".into(), "Noto Sans".into()]));
    assert_eq!(fonts.resolve_font(&terminal), fixed);
    assert_eq!(fonts.resolve_font(&terminal.clone().bold()), fonts.resolve_font(&crate::font("Noto Sans Mono").bold()));
    terminal.face_style = Some("Unavailable Studio Face".into());
    assert_eq!(fonts.resolve_font(&terminal), fixed);
    terminal.fallbacks = Some(crate::FontFallbacks::from_fonts(vec!["Noto Sans".into(), "Noto Sans Mono".into()]));
    assert_eq!(fonts.resolve_font(&terminal), ui);
    terminal.family = "Noto Sans Mono".into();
    assert_eq!(fonts.resolve_font(&terminal), fixed);
    assert_eq!(fonts.resolve_font(&ordinary), ui);
}

#[test]
fn a_missing_named_face_keeps_the_selected_family_and_weight() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let proportional = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let fonts = crate::TextSystem::new(Arc::new(font_catalog(vec![mono, proportional])));
    let global = fonts.resolve_font(&crate::font("Noto Sans Mono"));
    let mut requested = crate::font("Noto Sans");
    let regular = fonts.resolve_font(&requested);
    assert_ne!(regular, global);

    requested.face_style = Some("Bold".into());
    let named = fonts.resolve_font(&requested);
    assert_ne!(named, regular);
    requested.face_style = Some("Unavailable Studio Face".into());
    assert_eq!(fonts.resolve_font(&requested), regular);
    requested.weight = crate::FontWeight::BOLD;
    let mut weighted = requested.clone();
    weighted.face_style = None;
    let bold = fonts.resolve_font(&weighted);
    assert_ne!(bold, regular);
    assert_eq!(fonts.resolve_font(&requested), bold);

    // A missing family still follows the same global fallback. Neither
    // miss may replace a cached named face on a later lookup.
    requested.family = "Absent Studio Family".into();
    assert_eq!(fonts.resolve_font(&requested), global);
    requested.family = "Noto Sans".into();
    requested.weight = crate::FontWeight::NORMAL;
    requested.face_style = Some("Bold".into());
    assert_eq!(fonts.resolve_font(&requested), named);
}

#[test]
fn a_fixed_width_family_can_have_a_proportional_style() {
    // Give the two bundled fonts the same family name and give the
    // proportional face one style name of its own.
    let mut mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let mut proportional = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let family = name_records(&mut mono).iter_mut().find(|record| record[6..8] == 1u16.to_be_bytes()).unwrap();
    family[8..10].copy_from_slice(&(2 * "Noto Sans".len() as u16).to_be_bytes());
    let encoded = |name: &str| name.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<_>>();
    let medium = encoded("Medium");
    let at = proportional.windows(medium.len()).position(|bytes| bytes == medium).unwrap();
    proportional[at..at + medium.len()].copy_from_slice(&encoded("Narrow"));

    let system = font_catalog(vec![mono, proportional]);
    assert_eq!(system.monospaced_font_names(), ["Noto Sans"]);
    let mut narrow = crate::font("Noto Sans");
    narrow.face_style = Some("Narrow".into());
    system.font_id(&narrow).expect("the proportional style exists");
    let catalog = system.monospaced_font_styles("Noto Sans").unwrap();
    assert!(catalog.select("Narrow", crate::FontWeight::NORMAL).unwrap().missing);
    let regular = catalog.select("Regular", crate::FontWeight::NORMAL).unwrap();
    assert_eq!(regular.bold.name, "Bold");
}

#[test]
fn raster_faces_are_scoped_and_leave_advances_and_real_styles_alone() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let italic = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans-Italic[wght].ttf")).unwrap();
    let system = font_catalog(vec![mono, italic]);
    let regular = crate::font("Noto Sans Mono");
    let base = system.font_id(&regular).unwrap();
    let mut bold = regular.clone();
    bold.weight = crate::FontWeight::BOLD;
    let bold = system.font_id(&bold).unwrap();
    let mut slanted = crate::font("Noto Sans");
    slanted.style = FontStyle::Italic;
    let slanted = system.font_id(&slanted).unwrap();
    let weight = FontRaster { synthesize_bold: true, ..Default::default() };
    let slant = FontRaster { synthesize_italic: true, ..Default::default() };
    assert_eq!(system.raster_face(bold, weight), bold);
    assert_eq!(system.raster_face(slanted, slant), slanted);
    let glyph = system.glyph_for_char(base, 'M').unwrap();
    let variant = system.raster_face(base, slant);
    assert_ne!(variant, base);
    assert_eq!(system.raster_face(base, slant), variant);
    assert_eq!(system.raster_face(variant, slant), variant);
    assert_eq!(system.raster_face(variant, FontRaster::default()), base);
    assert_eq!(system.font_id(&regular).unwrap(), base);
    assert_eq!(system.glyph_for_char(variant, 'M'), Some(glyph));
    assert_eq!(system.advance(base, glyph).unwrap(), system.advance(variant, glyph).unwrap());
}

#[test]
fn hinting_changes_small_text_in_the_bundled_fonts() {
    let fonts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fonts");
    for (family, file) in [("Noto Sans", "NotoSans[wght].ttf"), ("Noto Sans Mono", "NotoSansMono[wght].ttf")] {
        let system = font_catalog(vec![std::fs::read(fonts.join(file)).unwrap()]);
        let font_id = system.font_id(&crate::font(family)).unwrap();
        let draw = |rendering| {
            let glyphs = system.draw_ahead(font_id, px(12.0), 1.0, rendering, &['H', 'e']);
            assert_eq!(glyphs.len(), 2 * SUBPIXEL_VARIANTS_X as usize);
            glyphs.into_iter().map(|(params, bounds)| system.rasterize_glyph(&params, bounds).unwrap()).collect::<Vec<_>>()
        };
        assert!(draw(TextRendering::Hinted) != draw(TextRendering::Unhinted), "hinting left {family} unchanged");
    }
}

#[test]
fn warmed_glyphs_have_the_same_strokes_and_slant_as_cold_glyphs() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let system = font_catalog(vec![mono]);
    let base = system.font_id(&crate::font("Noto Sans Mono")).unwrap();
    let ink = |raster| {
        let id = system.raster_face(base, raster);
        let mut total = 0u64;
        for rendering in [TextRendering::Hinted, TextRendering::Unhinted, TextRendering::Subpixel(SubpixelLayout::Rgb)] {
            let ahead = system.draw_ahead(id, px(12.0), 1.5, rendering, &['M']);
            assert!(!ahead.is_empty());
            for (params, bounds) in ahead {
                let warmed = system.rasterize_glyph(&params, bounds).unwrap();
                let (cold_bounds, cold) = system.0.write().draw(&params).unwrap();
                assert_eq!(cold_bounds, bounds);
                assert_eq!(warmed, (bounds.size, cold));
                total += warmed.1.iter().copied().map(u64::from).sum::<u64>();
            }
        }
        total
    };
    let original = ink(FontRaster::default());
    let bare = ink(FontRaster { no_smoothing: true, ..Default::default() });
    if darkening(12.0) >= 0.05 {
        assert!(original > bare);
    }
    assert!(ink(FontRaster { synthesize_bold: true, ..Default::default() }) > original);
    ink(FontRaster { synthesize_italic: true, ..Default::default() });
    assert_eq!(ink(FontRaster::default()), original);
}

#[test]
fn font_styles_keep_the_contrast_between_regular_and_bold() {
    let mono = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let italic = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans-Italic[wght].ttf")).unwrap();
    let system = font_catalog(vec![mono, italic]);
    assert!(system.monospaced_font_styles("Noto Sans").unwrap().styles.is_empty(), "italic instances aren't upright styles");
    let catalog = system.monospaced_font_styles("Noto Sans Mono").unwrap();
    let medium = catalog.select("Medium", crate::FontWeight::NORMAL).unwrap();
    assert!(!medium.missing);
    assert_eq!(medium.normal.weight, crate::FontWeight(500.0));
    // The bundled family stops at Bold. A family with a wider range
    // can keep the full 300-unit difference on either side of Regular.
    assert_eq!(medium.bold.weight, crate::FontWeight::BOLD);
    let mut range = catalog.clone();
    let face = |name: &str, weight| crate::FontFaceStyle { name: name.into(), weight, ..medium.normal.clone() };
    range.styles.insert(0, face("Light", crate::FontWeight::LIGHT));
    range.styles.push(face("ExtraBold", crate::FontWeight::EXTRA_BOLD));
    assert_eq!(range.select("Light", crate::FontWeight::NORMAL).unwrap().bold.weight, crate::FontWeight::SEMIBOLD);
    assert_eq!(range.select("Medium", crate::FontWeight::NORMAL).unwrap().bold.weight, crate::FontWeight::EXTRA_BOLD);
    range.styles.retain(|s| s.weight != crate::FontWeight::BOLD);
    let tied = range.select("", crate::FontWeight::NORMAL).unwrap();
    assert_eq!(tied.bold.weight, crate::FontWeight::EXTRA_BOLD, "a tie goes to the heavier face");
    let mut pair = catalog.clone();
    pair.styles.retain(|s| matches!(s.name.as_str(), "Regular" | "Bold"));
    assert_eq!(pair.select("", crate::FontWeight::NORMAL).unwrap().bold.name, "Bold");
    let normal = system.font_id(&medium.normal.font(catalog.family.clone())).unwrap();
    let bold = system.font_id(&medium.bold.font(catalog.family.clone())).unwrap();
    assert_ne!(normal, bold);
    assert_eq!(system.advance(normal, system.glyph_for_char(normal, 'M').unwrap()).unwrap().width, system.advance(bold, system.glyph_for_char(bold, 'M').unwrap()).unwrap().width);
    let heaviest = catalog.styles.last().unwrap();
    let selected = catalog.select(&heaviest.name, crate::FontWeight::NORMAL).unwrap();
    assert_eq!(selected.normal, selected.bold);
    let missing = catalog.select("Retired style", crate::FontWeight(900.0)).unwrap();
    assert!(missing.missing);
    assert_eq!(missing.normal.name, "Regular");
    let carried = catalog.select("", crate::FontWeight(500.0)).unwrap();
    assert_eq!(carried.normal.name, "Medium");
    assert!(!carried.missing);
}

#[test]
fn font_styles_do_not_invent_faces_for_a_static_medium_font() {
    let mut data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSansMono[wght].ttf")).unwrap();
    let medium_id = {
        let font = FontRef::new(&data).unwrap();
        font.named_instances().iter().find(|i| font.localized_strings(i.subfamily_name_id()).english_or_first().unwrap().to_string() == "Medium").unwrap().subfamily_name_id().to_u16()
    };
    let records = name_records(&mut data);
    let medium = records.iter().find(|r| r[6..8] == medium_id.to_be_bytes()).unwrap();
    let description: [u8; 4] = medium[8..12].try_into().unwrap();
    for record in records {
        if [2, 17].contains(&u16::from_be_bytes(record[6..8].try_into().unwrap())) {
            record[8..12].copy_from_slice(&description);
        }
    }
    let os2 = table_offset(&mut data, b"OS/2");
    data[os2 + 4..os2 + 6].copy_from_slice(&500u16.to_be_bytes());
    table_record(&mut data, b"fvar")[..4].copy_from_slice(b"xvar");
    let system = font_catalog(vec![data]);
    let catalog = system.monospaced_font_styles("Noto Sans Mono").unwrap();
    assert_eq!(catalog.styles.iter().map(|s| (s.name.as_str(), s.weight)).collect::<Vec<_>>(), [("Medium", crate::FontWeight(500.0))]);
    let selected = catalog.select("Removed style", crate::FontWeight::NORMAL).unwrap();
    assert!(selected.missing);
    assert_eq!(selected.normal, selected.bold, "a single-face family must not invent heavier styles");
    let face = system.font_id(&selected.normal.font(catalog.family.clone())).unwrap();
    assert!(system.glyph_for_char(face, 'M').is_some());
}

/// A word joiner (U+2060) inside a word takes no room and draws
/// nothing: "Air⁠Pods" (joined so Chrome lists Olo's sources by their
/// names, `olo_system::audio::listed_name`) lays out as "AirPods" does.
#[test]
fn a_word_joiner_is_nothing_to_see() {
    let system = OloTextSystem::new();
    let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).expect("Olo's Noto Sans");
    system.add_fonts(vec![Cow::Owned(data)]).unwrap();
    let id = system.font_id(&crate::font("Noto Sans")).unwrap();
    let line = |t: &str| system.layout_line(t, px(13.0), &[FontRun { len: t.len(), font_id: id, size: None }]);
    let (plain, joined) = (line("AirPods Pro"), line("Air\u{2060}Pods Pro"));
    assert_eq!(plain.width, joined.width);
    // Each letter where it was (the joiner's 3 bytes, at 3, between).
    let at = |l: &crate::LineLayout, index: usize| l.runs.iter().flat_map(|r| r.glyphs.iter()).find(|g| g.index == index).map(|g| g.position.x);
    for i in [0, 1, 2, 3, 4, 8] {
        let j = if i < 3 { i } else { i + 3 };
        assert_eq!(at(&plain, i), at(&joined, j), "the letter at {i}");
    }
}

/// How long a line never laid out before takes, as a table's cells
/// are (`cargo test --release -p olo-interface shaping_cost -- --ignored --nocapture`).
#[test]
#[ignore]
fn shaping_cost() {
    let system = OloTextSystem::new();
    let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).expect("Olo's Noto Sans");
    system.add_fonts(vec![Cow::Owned(data)]).unwrap();
    let id = system.font_id(&crate::font("Noto Sans")).unwrap();
    let cells = |n: usize, round: usize| -> Vec<String> {
        (0..n)
            .map(|i| match i % 6 {
                0 => format!("{}", 100_000 + i * 7 + round * 1_000_000),
                1 => format!("{}.{} MB", i % 997, round),
                2 => format!("kworker/u{}:{}-events_unbound{round}", i % 64, i % 9),
                3 => format!("{}:{:02}.{:02}", i % 60, i % 59, round % 100),
                4 => format!("{}.{} KB/s", i % 512, round),
                _ => format!("Nov {} {:02}:{:02}", 1 + i % 30, i % 24, round % 60),
            })
            .collect()
    };
    // (Warm: the faces' tables, plans.)
    for line in cells(500, 0) {
        system.layout_line(&line, px(13.0), &[FontRun { len: line.len(), font_id: id, size: None }]);
    }
    let mut best = f64::MAX;
    for round in 1..8 {
        let lines = cells(1000, round);
        let t = std::time::Instant::now();
        for line in &lines {
            system.layout_line(line, px(13.0), &[FontRun { len: line.len(), font_id: id, size: None }]);
        }
        best = best.min(t.elapsed().as_secs_f64() * 1e6 / lines.len() as f64);
    }
    eprintln!("a new line laid out in {best:.2} µs");
}

/// The LCD filter redistributes ink across a row but preserves its sum.
/// Compare the uprights and crossbar of the same 24-pixel H with and
/// without darkening, so the face's own stroke widths cancel out.
#[test]
fn lcd_darkening_grows_both_stems_equally() {
    let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).unwrap();
    let font = FontRef::new(&data).unwrap();
    let outlines = font.outline_glyphs();
    let glyph_id = GlyphId(font.charmap().map('H').unwrap().to_u32());
    let mut raster = ab_glyph_rasterizer::Rasterizer::new(0, 0);
    for layout in [SubpixelLayout::Rgb, SubpixelLayout::Bgr] {
        for x in 0..SUBPIXEL_VARIANTS_X {
            let mut widths = |scale| {
                let params = RenderGlyphParams {
                    font_id: FontId(0),
                    glyph_id,
                    font_size: px(24.0 / scale),
                    subpixel_variant: point(x, 0),
                    scale_factor: scale,
                    is_emoji: false,
                    rendering: TextRendering::Subpixel(layout),
                };
                let (bounds, pixels) = draw_outline(&outlines, &Location::default(), None, &mut raster, &params, 24.0, FontRaster::default()).unwrap();
                let (w, h) = (bounds.size.width.0 as usize, bounds.size.height.0 as usize);
                let coverage = |i| pixels[4 * i..4 * i + 3].iter().map(|&c| f32::from(c)).sum::<f32>() / (3.0 * 255.0);
                let uprights = (0..w).map(|col| coverage(w * (h / 4) + col)).sum::<f32>() / 2.0;
                let crossbar = (0..h).map(|row| coverage(w * row + w / 2)).sum::<f32>();
                (uprights, crossbar)
            };
            let (v, h) = widths(1.0);
            let (vv, hh) = widths(2.0);
            let (vertical, horizontal) = (vv - v, hh - h);
            let expected = 2.0 * darkening(12.0).max(0.0);
            assert!((vertical - horizontal).abs() < 0.015 && (horizontal - expected).abs() < 0.015, "{layout:?} variant {x}, vertical {vertical}, horizontal {horizontal}, expected {expected}");
        }
    }
}

/// Kurbo counts crossings of a horizontal ray from each sample. Keep
/// only the original segments that can cross a ray inside each pixel row.
fn winding_rows(path: &kurbo::BezPath, top: f64, height: usize) -> Vec<kurbo::BezPath> {
    use kurbo::Shape as _;
    let segments: Vec<_> = path.segments().map(|segment| (segment, segment.bounding_box())).collect();
    (0..height)
        .map(|row| {
            let y = top + row as f64;
            let crossing = segments.iter().filter_map(|(segment, bounds)| (bounds.y0 < y + 1.0 && bounds.y1 > y).then_some(*segment));
            kurbo::BezPath::from_path_segments(crossing)
        })
        .collect()
}

/// A glyph with sharp corners (w, v, A), emboldened as small text
/// is, never spills out of its bitmap: a pixel its outline doesn't
/// touch stays empty, at every size, scale and subpixel offset. (A
/// w's points once reached past its box, and the rows they crossed
/// were left grey: a box round the letter.)
#[test]
fn sharp_glyphs_stay_in_their_box() {
    use kurbo::Shape as _;
    // An outline that grazes a pixel between samples can leave a little ink.
    const MAX_STRAY_INK: u8 = 24;
    let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).expect("Olo's Noto Sans");
    let font = FontRef::new(&data).expect("a font");
    let outlines = font.outline_glyphs();
    let charmap = font.charmap();
    let mut raster = ab_glyph_rasterizer::Rasterizer::new(0, 0);
    let mut worst = (0u8, String::new());
    for ch in "wvWVyAMk".chars() {
        let glyph_id = charmap.map(ch).expect("in the font");
        let glyph = outlines.get(glyph_id).expect("an outline");
        for points in [9.0f32, 10.5, 11.0, 12.0, 13.0, 15.0, 18.0, 20.0] {
            for scale in [1.0f32, 1.5, 2.0] {
                for x in 0..SUBPIXEL_VARIANTS_X {
                    let params = RenderGlyphParams {
                        font_id: FontId(0),
                        glyph_id: GlyphId(glyph_id.to_u32()),
                        font_size: px(points),
                        subpixel_variant: point(x, 0),
                        scale_factor: scale,
                        is_emoji: false,
                        rendering: TextRendering::Unhinted,
                    };
                    let ppem = points * scale;
                    let (b, pixels) = draw_outline(&outlines, &Location::default(), None, &mut raster, &params, ppem, FontRaster::default()).expect("drawn");
                    // The outline as drawn: placed and emboldened alike.
                    let mut path = kurbo::BezPath::new();
                    let mut pen = Pen { path: &mut path, x: f64::from(x) / f64::from(SUBPIXEL_VARIANTS_X) };
                    glyph.draw(DrawSettings::unhinted(Ppem::new(ppem), &Location::default()), &mut pen).expect("an outline");
                    let path = embolden(&path, f64::from(darkening(points) * scale / 2.0));
                    let (w, h) = (b.size.width.0 as usize, b.size.height.0 as usize);
                    let rows = winding_rows(&path, f64::from(b.origin.y.0), h);
                    for (i, &a) in pixels.iter().enumerate() {
                        if a <= MAX_STRAY_INK {
                            continue;
                        }
                        let path = &rows[i / w];
                        let (px0, py0) = ((i % w) as f64 + f64::from(b.origin.x.0), (i / w) as f64 + f64::from(b.origin.y.0));
                        let touched = (0..64).any(|k| path.winding(kurbo::Point::new(px0 + (k % 8) as f64 / 8.0 + 1.0 / 16.0, py0 + (k / 8) as f64 / 8.0 + 1.0 / 16.0)) != 0);
                        if !touched && a > worst.0 {
                            worst = (a, format!("{ch:?} at {points} pt, {scale}×, variant {x}, pixel {} of {w}×{h}", i));
                        }
                    }
                }
            }
        }
    }
    assert!(worst.0 <= MAX_STRAY_INK, "ink outside the outline: {}/255 ({})", worst.0, worst.1);
}

/// Glyphs are filled to their true coverage: each pixel of Noto
/// Sans's letters, emboldened as small text is, at the sizes text
/// takes at every scale and a subpixel offset, within a few levels of
/// grey of 16 × 16 samples of the outline (vello_cpu's fill, before,
/// was up to 57 levels off on curves).
#[test]
fn fill_is_exact() {
    use kurbo::Shape as _;
    let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fonts/NotoSans[wght].ttf")).expect("Olo's Noto Sans");
    let font = FontRef::new(&data).expect("a font");
    let outlines = font.outline_glyphs();
    let charmap = font.charmap();
    let mut raster = ab_glyph_rasterizer::Rasterizer::new(0, 0);
    let (mut worst, mut total, mut n) = (0u32, 0u64, 0u64);
    for ppem in [10.5f32, 13.0, 16.5, 22.0, 36.0] {
        for ch in "AaBgQ@&8e(ß".chars() {
            let Some(glyph) = charmap.map(ch).and_then(|g| outlines.get(g)) else {
                continue;
            };
            let mut path = kurbo::BezPath::new();
            let mut pen = Pen { path: &mut path, x: 0.3 };
            glyph.draw(DrawSettings::unhinted(Ppem::new(ppem), &Location::default()), &mut pen).expect("an outline");
            let path = embolden(&path, 0.05);
            let b = path.control_box();
            let (x0, y0) = (b.x0.floor(), b.y0.floor());
            let (w, h) = ((b.x1.ceil() - x0) as usize, (b.y1.ceil() - y0) as usize);
            let ours = fill(&mut raster, &path, (-x0, -y0), w, h);
            let rows = winding_rows(&path, y0, h);
            for (i, &a) in ours.iter().enumerate() {
                let path = &rows[i / w];
                let (x, y) = ((i % w) as f64 + x0, (i / w) as f64 + y0);
                let inside = (0..256).filter(|k| path.winding(kurbo::Point::new(x + (k % 16) as f64 / 16.0 + 1.0 / 32.0, y + (k / 16) as f64 / 16.0 + 1.0 / 32.0)) != 0).count();
                let d = (i32::from(a) - (inside as f64 * 255.0 / 256.0).round() as i32).unsigned_abs();
                worst = worst.max(d);
                total += u64::from(d);
                n += 1;
            }
        }
    }
    let mean = total as f64 / n as f64;
    // (The samples are within a few levels themselves.)
    assert!(worst <= 10 && mean < 1.5, "worst {worst}/255, mean {mean:.3}/255 over {n} pixels");
}

/// Emboldening grows a square by `r` on every side, and shrinks a
/// hole in it, whichever way its contours run.
#[test]
fn embolden_grows_outlines_and_shrinks_holes() {
    use kurbo::Shape as _;
    for flip in [false, true] {
        let square = |x0: f64, y0: f64, s: f64, cw: bool| {
            let mut pts = vec![(x0, y0), (x0 + s, y0), (x0 + s, y0 + s), (x0, y0 + s)];
            if !cw {
                pts.reverse();
            }
            pts
        };
        let mut path = kurbo::BezPath::new();
        for (contour, cw) in [(square(0.0, 0.0, 10.0, !flip), !flip), (square(3.0, 3.0, 4.0, flip), flip)] {
            let _ = cw;
            path.move_to(contour[0]);
            for p in &contour[1..] {
                path.line_to(*p);
            }
            path.close_path();
        }
        let grown = embolden(&path, 0.5);
        // Outer 11 × 11, hole 3 × 3.
        assert!((grown.area().abs() - (121.0 - 9.0)).abs() < 1e-9, "{}", grown.area());
    }
}
