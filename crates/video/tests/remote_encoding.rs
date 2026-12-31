//! Remote Desktop's CPU encoder at the screen size reported in #345.

use std::{collections::BTreeMap, time::Instant};

use olo_video::{H264, Order, nal_units};
use openh264::{decoder::Decoder, formats::YUVSource as _};

#[test]
#[ignore = "compare release builds with one and several available CPUs"]
fn scrolling_desktop_at_30_fps() {
    const W: usize = 2126;
    const H: usize = 1166;
    const STEP: usize = 13;
    const FRAMES: usize = 60;

    // Scroll a page of text and textured pictures by moving the viewport.
    // The gray margins identify each row of the page after decoding.
    let stride = W * 4;
    let mut page = vec![0; stride * (H + (FRAMES - 1) * STEP)];
    let mut seed = 345u32;
    for (y, row) in page.chunks_exact_mut(stride).enumerate() {
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = (seed >> 27) as u8;
            *pixel = if x % 512 < 64 {
                let gray = (32 + (y / STEP * 73 + x / 512 * 29) % 192) as u8;
                [gray, gray, gray, 255]
            } else if y % 320 < 192 {
                let shade = (((x / 4) ^ (y / 3)) & 127) as u8 + grain;
                [shade + 52, 205 - shade, shade + 24, 255]
            } else if y % 24 < 14 && x % 10 < 7 && (x / 10 + y / 24) % 17 < 14 {
                [55, 40, 30, 255]
            } else {
                [237, 239, 242, 255]
            };
        }
    }

    let mut encoder = H264::for_remote_desktop(W as u32, H as u32, 30).unwrap();
    let mut frames = Vec::with_capacity(FRAMES);
    let mut ms = [0.0; FRAMES];
    for (i, elapsed) in ms.iter_mut().enumerate() {
        let view = &page[i * STEP * stride..][..H * stride];
        let start = Instant::now();
        let (bits, _) = encoder.encode(view, stride, Order::Bgra).unwrap();
        *elapsed = start.elapsed().as_secs_f64() * 1000.0;
        frames.push(bits);
    }
    drop(encoder);

    let mut decoder = Decoder::new().unwrap();
    let mut slices = BTreeMap::new();
    for (i, bits) in frames.iter().enumerate() {
        let count = nal_units(bits).iter().filter(|u| matches!(u[0] & 31, 1 | 5)).count();
        assert!(count > 0);
        *slices.entry(count).or_insert(0) += 1;
        let picture = decoder.decode(bits).unwrap().expect("a picture");
        assert_eq!(picture.dimensions(), (W, H));
        for (x, y) in [(32, 6), (1056, 565), (2080, 1150)] {
            let wanted = page[(i * STEP + y) * stride + x * 4];
            let seen = picture.y()[y * picture.strides().0 + x];
            assert!(seen.abs_diff(wanted) < 24, "frame {i} at ({x}, {y}) was {seen}, expected {wanted}");
        }
    }

    ms.sort_unstable_by(f64::total_cmp);
    let median = (ms[FRAMES / 2 - 1] + ms[FRAMES / 2]) / 2.0;
    let p95 = ms[(FRAMES * 95).div_ceil(100) - 1];
    let late = ms.iter().filter(|&&t| t > 1000.0 / 30.0).count();
    let fps = FRAMES as f64 * 1000.0 / ms.iter().sum::<f64>();
    let bytes = frames.iter().map(Vec::len).sum::<usize>();
    let largest = frames.iter().map(Vec::len).max().unwrap();
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    eprintln!("{W}×{H}, {cpus} CPUs available, {FRAMES} frames, {bytes} bytes, largest {largest} bytes, frames by slice count {slices:?}");
    eprintln!("Encoding at {fps:.1} fps, median {median:.2} ms, p95 {p95:.2} ms, {late} over 33.33 ms");
}
