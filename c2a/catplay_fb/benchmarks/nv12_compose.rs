//! Standalone benchmark of the actual allocation-free NV12 compositor.
//! Host heap mappings only; not a DMA or target bandwidth benchmark.
#[path = "../src/nv12_composition.rs"]
mod nv12_composition;

use nv12_composition::{Nv12Blit, Nv12Layout, Nv12Rect, compose_nv12};
use std::{hint::black_box, time::Instant};

const W: usize = 400;
const H: usize = 480;
const SENTINEL: u8 = 0xa5;
const PAYLOAD: usize = 2 * W * H * 3 / 2;

fn layout(width: usize, stride: usize, uv_offset: usize) -> Nv12Layout {
    Nv12Layout {
        width,
        height: H,
        y_stride: stride,
        uv_stride: stride,
        uv_offset,
    }
}
fn len(l: Nv12Layout) -> usize {
    l.uv_offset + l.uv_stride * l.height / 2 + 32
}

// Distinct luma gradients and asymmetric U,V gradients. Phase alternates
// between precomputed frames; no fixture generation is timed.
fn y_value(pane: usize, phase: usize, x: usize, y: usize) -> u8 {
    (16 + (pane * 73 + phase * 37 + x * 3 + y * 5) % 220) as u8
}
fn uv_value(pane: usize, phase: usize, x: usize, y: usize) -> u8 {
    if x % 2 == 0 {
        (25 + (pane * 65 + phase * 11 + x + y * 3) % 100) as u8
    } else {
        (135 + (pane * 47 + phase * 19 + x * 3 + y) % 100) as u8
    }
}
fn source(l: Nv12Layout, pane: usize, phase: usize) -> Vec<u8> {
    let mut bytes = vec![SENTINEL; len(l)];
    for row in 0..H {
        for x in 0..W {
            bytes[row * l.y_stride + x] = y_value(pane, phase, x, row);
        }
    }
    for row in 0..H / 2 {
        for x in 0..W {
            bytes[l.uv_offset + row * l.uv_stride + x] = uv_value(pane, phase, x, row);
        }
    }
    bytes
}
fn expected(l: Nv12Layout, phase: usize) -> Vec<u8> {
    // Construct the entire expected destination by pixel coordinates, without
    // invoking composition or using source row-copy logic. Verify padding too.
    let mut bytes = vec![SENTINEL; len(l)];
    for row in 0..H {
        for x in 0..2 * W {
            bytes[row * l.y_stride + x] = y_value(x / W, phase, x % W, row);
        }
    }
    for row in 0..H / 2 {
        for x in 0..2 * W {
            bytes[l.uv_offset + row * l.uv_stride + x] = uv_value(x / W, phase, x % W, row);
        }
    }
    bytes
}
fn copy(dst: &mut [u8], dl: Nv12Layout, sl: [Nv12Layout; 2], sources: &[Vec<u8>; 2]) {
    let rect = Nv12Rect {
        x: 0,
        y: 0,
        width: W,
        height: H,
    };
    let blits = [
        Nv12Blit {
            source: &sources[0],
            layout: sl[0],
            source_rect: rect,
            dest_x: 0,
            dest_y: 0,
        },
        Nv12Blit {
            source: &sources[1],
            layout: sl[1],
            source_rect: rect,
            dest_x: W,
            dest_y: 0,
        },
    ];
    compose_nv12(black_box(dst), dl, black_box(&blits)).expect("valid NV12 composition");
}

fn run(name: &str, sl: [Nv12Layout; 2], dl: Nv12Layout, iterations: usize) {
    let frames = [
        [source(sl[0], 0, 0), source(sl[1], 1, 0)],
        [source(sl[0], 0, 1), source(sl[1], 1, 1)],
    ];
    let reference = [expected(dl, 0), expected(dl, 1)];
    let mut dst = vec![SENTINEL; len(dl)];
    // Verify both phases and full padding before warmup.
    for phase in 0..2 {
        copy(&mut dst, dl, sl, &frames[phase]);
        assert_eq!(dst, reference[phase], "{name}: preflight phase {phase}");
    }
    for i in 0..32 {
        copy(&mut dst, dl, sl, &frames[i % 2]);
        black_box(&dst);
    }
    let mut times = Vec::with_capacity(iterations);
    let wall = Instant::now();
    for i in 0..iterations {
        let start = Instant::now();
        copy(&mut dst, dl, sl, &frames[i % 2]);
        black_box(&dst);
        times.push(start.elapsed().as_nanos());
    }
    let elapsed = wall.elapsed();
    assert_eq!(dst, reference[(iterations - 1) % 2], "{name}: final phase");
    // This is logical copied payload, not actual memory bus utilization.
    times.sort_unstable();
    let percentile = |p: usize| times[(iterations * p).div_ceil(100) - 1];
    println!(
        "{{\"case\":\"{name}\",\"iterations\":{iterations},\"payload_bytes_per_frame\":{PAYLOAD},\"logical_read_write_bytes_per_frame\":{},\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"max_ns\":{},\"wall_ns\":{},\"verified\":true}}",
        2 * PAYLOAD,
        percentile(50),
        percentile(95),
        percentile(99),
        times[iterations - 1],
        elapsed.as_nanos(),
    );
}
fn main() {
    let mut args = std::env::args().skip(1);
    let iterations: usize = args
        .next()
        .map_or(300, |s| s.parse().expect("integer iterations"));
    assert!(
        (1..=10000).contains(&iterations) && args.next().is_none(),
        "usage: nv12_compose [1..10000 iterations]"
    );
    run("packed", [layout(W, W, W * H); 2], layout(2 * W, 2 * W, 2 * W * H), iterations);
    run(
        "padded",
        [layout(W, 416, 416 * 512), layout(W, 432, 432 * 512)],
        layout(2 * W, 832, 832 * 512),
        iterations,
    );
}
