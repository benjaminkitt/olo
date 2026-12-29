use super::*;
use crate::{AtlasKey, ColorSpace, FontId, GlyphId, GlyphRun, Hsla, Painter, PlatformAtlas, RenderGlyphParams, SubpixelLayout, TextRendering, fill, linear_color_stop, linear_gradient, point, px, rgb, size};

/// Both runs reuse the same glyph. The LCD mask drops its green
/// stripe on the right so even a solid glyph checks channel coverage.
fn swatches(context: &BladeContext, lcd: bool) -> Scene {
    let dims = size(DevicePixels(8), DevicePixels(8));
    let key = AtlasKey::Glyph(RenderGlyphParams {
        font_id: FontId(0),
        glyph_id: GlyphId(7),
        font_size: px(12.),
        subpixel_variant: Default::default(),
        scale_factor: 1.,
        is_emoji: false,
        rendering: if lcd { TextRendering::Subpixel(SubpixelLayout::Rgb) } else { TextRendering::Hinted },
    });
    let tile = context.atlas.get_or_insert_with(&key, &mut || {
        let mut mask = vec![255; if lcd { 64 * 4 } else { 64 }];
        if lcd {
            for (i, pixel) in mask.chunks_exact_mut(4).enumerate() {
                if i % 8 >= 4 {
                    pixel[1] = 0;
                }
            }
        }
        Ok(Some((dims, mask.into())))
    }).unwrap().unwrap();
    let mut gfx = crate::scene::test_glyph_gfx(tile);
    let mut scene = Scene::recording();
    let (mut notes, mut state) = (crate::painter::Notes::default(), None);
    let at = |x: f32, y: f32| point(px(x), px(y));
    let rect = |x| Bounds::new(at(x, 0.), size(px(8.), px(8.)));
    let mut p = Painter::new(&mut gfx, &mut scene, &mut notes, &mut state, Bounds::default(), 1., vec![]);
    let color: Hsla = rgb(0xcd2e9f).into();
    let mut run = GlyphRun::default();
    p.paint_quad(fill(Bounds::new(at(0., 0.), size(px(120.), px(8.))), crate::black()));
    for (p3, x) in [(false, 0.), (true, 56.)] {
        p.with_display_p3(p3, |p| {
            p.paint_quad(fill(rect(x), color));
            p.paint_glyph_run(&mut run, at(x + 8., 0.), 0, |emit| emit(Point::default(), FontId(0), GlyphId(7), px(12.), color));
            let mut path = Path::new(at(x + 16., 0.));
            path.line_to(at(x + 24., 0.));
            path.line_to(at(x + 24., 8.));
            path.line_to(at(x + 16., 8.));
            p.paint_path(path, color);
            let tint = linear_gradient(90., linear_color_stop(color.opacity(0.0), 0.), linear_color_stop(color, 1.));
            p.paint_quad(fill(rect(x + 24.), tint));
            p.paint_quad(fill(rect(x + 32.), tint.color_space(ColorSpace::Oklab)));
            p.with_element_opacity(Some(0.5), |p| p.paint_quad(fill(rect(x + 40.), color.opacity(0.5)).corner_radii(px(1.))));
            p.with_display_p3(false, |p| p.paint_quad(fill(rect(x + 48.), color)));
        });
    }
    p.paint_quad(fill(rect(112.), color));
    scene.seal();
    let mut frame = Scene::default();
    frame.append(&scene, Point::default(), &Bounds::new(Point::default(), size(ScaledPixels(120.), ScaledPixels(8.))));
    frame.finish();
    frame
}

#[test]
#[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
fn display_p3_paint_uses_the_actual_target_and_leaves_regular_ink_alone() {
    check_targets(false);
}

#[test]
#[ignore = "live: needs Vulkan dual-source blending"]
fn display_p3_paint_converts_lcd_ink_before_applying_stripe_coverage() {
    check_targets(true);
}

// Offscreen targets normally take grayscale text. Use the window's LCD shader
// and blend factors on this test's private target without opening a window.
fn use_lcd(renderer: &mut OffscreenRenderer) {
    use gpu::ShaderData as _;
    assert!(renderer.gpu.capabilities().dual_source_blending);
    let source = format!("enable dual_source_blending;\n{}\n{}", include_str!("shaders.wgsl"), include_str!("subpixel.wgsl"));
    let shader = renderer.gpu.create_shader(gpu::ShaderDesc { source: &source });
    let pipeline = renderer.gpu.create_render_pipeline(gpu::RenderPipelineDesc {
        name: "subpixel-sprites",
        data_layouts: &[&ShaderMonoSpritesData::layout()],
        vertex: shader.at("vs_mono_sprite"),
        vertex_fetches: &[],
        primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
        depth_stencil: None,
        fragment: Some(shader.at("fs_subpixel_sprite")),
        color_targets: &[gpu::ColorTargetState {
            format: OFFSCREEN_FORMAT,
            blend: Some(gpu::BlendState {
                color: gpu::BlendComponent { src_factor: gpu::BlendFactor::One, dst_factor: gpu::BlendFactor::OneMinusSrc1, operation: gpu::BlendOperation::Add },
                alpha: gpu::BlendComponent { src_factor: gpu::BlendFactor::One, dst_factor: gpu::BlendFactor::OneMinusSrc1Alpha, operation: gpu::BlendOperation::Add },
            }),
            write_mask: gpu::ColorWrites::default(),
        }],
        multisample_state: gpu::MultisampleState::default(),
    });
    let slot = &mut Arc::get_mut(&mut renderer.pipelines).expect("private pipeline set").mono_sprites;
    let mut grayscale = std::mem::replace(slot, pipeline);
    renderer.gpu.destroy_render_pipeline(&mut grayscale);
}

fn check_targets(lcd: bool) {
    let context = BladeContext::new().expect("a Vulkan device for the offscreen check");
    let scene = swatches(&context, lcd);
    let mut renderer = OffscreenRenderer::new(&context);
    drop(context);
    if lcd {
        use_lcd(&mut renderer);
    }
    // These are target channel values before the compositor. The ordinary
    // offscreen texture supplies the sRGB fallback with no display attached.
    let ink = [205, 46, 159];
    for (target, normal, tagged) in [(crate::Gamut::Srgb, ink, [224, 0, 163]), (crate::Gamut::DisplayP3, [188, 61, 155], ink)] {
        renderer.test_target = target;
        let frame = renderer.record(&scene, 120, 8);
        let picture = read_back(&renderer.gpu, frame).unwrap();
        let pixels = image::load_from_memory(&picture.png).unwrap().to_rgba8();
        let check = |x, want: [u8; 3]| {
            let got = pixels.get_pixel(x, 4).0;
            assert!(got[..3].iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 2), "{target:?} x={x}, got {got:?}, expected {want:?}");
        };
        for (x, rgb) in [(0, normal), (56, tagged)] {
            for at in [3, 11, 18] {
                check(x + at, rgb);
            }
            check(x + 14, if lcd { [rgb[0], 0, rgb[2]] } else { rgb });
            // The same opacity ramp in the two interpolation spaces.
            // Sample at the pixel centres, 1.5 and 6.5 pixels into 8.
            for origin in [x + 24, x + 32] {
                check(origin + 1, rgb.map(|c| (u16::from(c) * 3 / 16) as u8));
                check(origin + 6, rgb.map(|c| (u16::from(c) * 13 / 16) as u8));
            }
            check(x + 43, rgb.map(|c| c / 4));
            check(x + 51, normal);
        }
        check(115, normal);
    }
}
