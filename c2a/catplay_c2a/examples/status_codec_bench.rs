//! Reproducible native HOST comparison; not a firmware target benchmark.
//!
//! This example uses a representative, redacted status snapshot from the
//! real CatPlay DTO. It intentionally excludes any live hardware or services.
//! Run: cargo run --locked -j1 -p catplay_c2a --example status_codec_bench --no-default-features
use catplay_c2a::status::{Availability, Dimensions, DisplayState, ErrorCode, ErrorOrigin, LinkState, StatusSnapshot};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    io::Cursor,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

struct CountAlloc;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size, Ordering::Relaxed);
        unsafe { System.realloc(ptr, old, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOC: CountAlloc = CountAlloc;

fn fixture() -> StatusSnapshot {
    let mut s = StatusSnapshot {
        schema_version: 1,
        captured_at: "2026-11-23T02:30:00Z".to_owned(),
        source: Default::default(),
        revisions: Default::default(),
        links: Default::default(),
        displays: Default::default(),
        platform: Default::default(),
        acceptance: Default::default(),
        last_error: Default::default(),
    };
    s.source.availability = Availability::Available;
    s.source.last_transition_at = Some("2026-11-23T02:29:58Z".to_owned());
    s.links.car_usb = LinkState::Connected;
    s.links.phone_session = LinkState::Connected;
    s.displays.main = DisplayState::Active;
    s.displays.alternate = DisplayState::Unsupported;
    s.displays.negotiated = Dimensions {
        width_px: Some(800),
        height_px: Some(480),
        max_fps: Some(60),
        dpi: Some(160),
    };
    s.last_error.code = Some(ErrorCode::TransportUnavailable);
    s.last_error.origin = Some(ErrorOrigin::Engine);
    s.platform.ram_bytes = Some(64 * 1024 * 1024);
    s
}

fn measure(name: &str, iterations: usize, mut run: impl FnMut()) {
    // JIT-free native code, but still a native HOST, not an ARM target.
    for _ in 0..150 {
        run()
    }
    CALLS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    let start = Instant::now();
    for _ in 0..iterations {
        run()
    }
    let us = start.elapsed().as_secs_f64() * 1_000_000.0 / iterations as f64;
    let calls = CALLS.load(Ordering::Relaxed) as f64 / iterations as f64;
    let bytes = BYTES.load(Ordering::Relaxed) as f64 / iterations as f64;
    println!("{name:19} {us:10.3} us/op  {calls:5.2} allocations/op  {bytes:8.1} B requested/op");
}

fn main() {
    let iterations = std::env::var("CATPLAY_CODEC_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000usize)
        .clamp(500, 100_000);
    let s = fixture();
    let json = serde_json::to_vec(&s).expect("status fixture serializes");
    let mut postcard_scratch = [0u8; 4096];
    let encoded = postcard::to_slice(&s, &mut postcard_scratch).expect("postcard fits");
    let mut json_scratch = [0u8; 4096];
    let mut json_cursor = Cursor::new(json_scratch.as_mut_slice());
    serde_json::to_writer(&mut json_cursor, &s).expect("JSON fits stack buffer");
    let produced = json_cursor.position() as usize;
    drop(json_cursor);
    assert_eq!(&json_scratch[..produced], json);
    println!(
        "CatPlay status fixture: JSON={} B, Postcard={} B, iters={iterations}; native host ONLY",
        json.len(),
        encoded.len()
    );
    // No logging or heap instrumentation outside the measured encode scope.
    measure("json/to_string", iterations, || {
        black_box(serde_json::to_string(black_box(&s)).unwrap());
    });
    measure("json/to_vec", iterations, || {
        black_box(serde_json::to_vec(black_box(&s)).unwrap());
    });
    measure("json/sized_vec", iterations, || {
        let mut bytes = Vec::with_capacity(1024);
        serde_json::to_writer(&mut bytes, black_box(&s)).unwrap();
        black_box(bytes);
    });
    let mut reused = Vec::with_capacity(4096);
    measure("json/reused_vec", iterations, || {
        reused.clear();
        serde_json::to_writer(&mut reused, black_box(&s)).unwrap();
        black_box(&reused);
    });
    let mut buffer = [0u8; 4096];
    measure("json/cursor_stack", iterations, || {
        let mut writer = Cursor::new(buffer.as_mut_slice());
        serde_json::to_writer(&mut writer, black_box(&s)).unwrap();
        black_box(writer.position());
    });
    let mut postcard_buffer = [0u8; 4096];
    measure("postcard/to_slice", iterations, || {
        black_box(postcard::to_slice(black_box(&s), &mut postcard_buffer).unwrap());
    });
    measure("json/parse_value", iterations, || {
        black_box(serde_json::from_slice::<serde_json::Value>(black_box(&json)).unwrap());
    });
    // Avoid stale assumptions: this intentionally does not time the firmware's
    // typed first parse or allocations in IO, TLS, or the Linux page cache.
}
