use catplay_raster::demoscene::*;

const ACTIVE: [VisualMode; 4] = [
    VisualMode::LogoPulse,
    VisualMode::Plasma,
    VisualMode::Starfield,
    VisualMode::RetroBars,
];
const GUARD: u8 = 1;

struct Planes {
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// Exactly sized planes: the last row has no padding.
fn planes(width: usize, height: usize, stride: usize) -> Planes {
    Planes {
        y: vec![GUARD; stride * (height - 1) + width],
        uv: vec![GUARD; stride * (height / 2 - 1) + width],
    }
}

fn render(mode: VisualMode, t: u32, width: usize, height: usize, stride: usize) -> Planes {
    let mut p = planes(width, height, stride);
    assert!(render_frame(mode, t, &mut p.y, &mut p.uv, width, height, stride));
    p
}

#[test]
fn menu_metadata_round_trips() {
    let ids: Vec<_> = VisualMode::ALL.iter().map(|mode| mode.id()).collect();
    assert_eq!(ids, ["off", "logo_pulse", "plasma", "starfield", "retro_bars"]);
    for mode in VisualMode::ALL {
        assert_eq!(VisualMode::parse(mode.id()), mode);
        assert!(!mode.label().is_empty());
        assert!(!mode.description().is_empty());
    }
}

#[test]
fn unknown_values_parse_as_off() {
    for value in ["", "Plasma", " plasma", "plasma\0", "logo-pulse", "matrix"] {
        assert_eq!(VisualMode::parse(value), VisualMode::Off, "{value:?}");
    }
    assert_eq!(VisualMode::default(), VisualMode::Off);
}

#[test]
fn off_leaves_the_waiting_screen_alone() {
    let mut p = planes(64, 48, 64);
    assert!(!render_frame(VisualMode::Off, 0, &mut p.y, &mut p.uv, 64, 48, 64));
    assert!(p.y.iter().chain(&p.uv).all(|&b| b == GUARD));
}

#[test]
fn invalid_dimensions_are_rejected_without_writes() {
    let mut y = vec![GUARD; 64 * 64];
    let mut uv = vec![GUARD; 64 * 32];
    let cases = [
        (0, 48, 64),
        (64, 0, 64),
        (63, 48, 64),
        (64, 47, 64),
        (64, 48, 63),
        (64, 48, 0),
        (64, 48, MAX_STRIDE + 1),
        (MAX_WIDTH + 2, 2, MAX_WIDTH + 2),
        (2, MAX_HEIGHT + 2, 2),
        (usize::MAX - 1, 2, usize::MAX),
        (2, usize::MAX - 1, 2),
        (2, 2, usize::MAX),
    ];
    for mode in VisualMode::ALL {
        for (width, height, stride) in cases {
            assert!(
                !render_frame(mode, 7, &mut y, &mut uv, width, height, stride),
                "{mode:?} {width}x{height}/{stride}"
            );
        }
    }
    assert!(y.iter().chain(&uv).all(|&b| b == GUARD));
}

#[test]
fn short_planes_are_rejected_without_writes() {
    for mode in ACTIVE {
        let mut p = planes(64, 48, 80);
        let (y_len, uv_len) = (p.y.len(), p.uv.len());
        assert!(!render_frame(mode, 0, &mut p.y[..y_len - 1], &mut p.uv, 64, 48, 80));
        assert!(!render_frame(mode, 0, &mut p.y, &mut p.uv[..uv_len - 1], 64, 48, 80));
        assert!(!render_frame(mode, 0, &mut [], &mut [], 64, 48, 80));
        assert!(p.y.iter().chain(&p.uv).all(|&b| b == GUARD));
    }
}

#[test]
fn only_visible_bytes_are_written() {
    let (width, height, stride) = (66, 50, 80);
    for mode in ACTIVE {
        // Oversized planes, including an odd-length tail.
        let mut y = vec![GUARD; stride * height + 37];
        let mut uv = vec![GUARD; stride * height / 2 + 37];
        for t in [0, 1, 1000, u32::MAX] {
            assert!(render_frame(mode, t, &mut y, &mut uv, width, height, stride));
        }
        for (plane, rows) in [(&y, height), (&uv, height / 2)] {
            for (i, &byte) in plane.iter().enumerate() {
                let visible = i / stride < rows && i % stride < width;
                // Every active pixel is painted with a value in video range.
                assert_eq!(byte != GUARD, visible, "{mode:?} byte {i}");
            }
        }
    }
}

#[test]
fn extreme_shapes_render() {
    let shapes = [
        (2, 2),
        (2, MAX_HEIGHT),
        (MAX_WIDTH, 2),
        (4, 1080),
        (1920, 4),
        (MAX_WIDTH, MAX_HEIGHT),
    ];
    for mode in ACTIVE {
        for (width, height) in shapes {
            for t in [0, 63, u32::MAX] {
                render(mode, t, width, height, width);
            }
        }
    }
}

#[test]
fn frames_are_deterministic_and_animate() {
    for mode in ACTIVE {
        for (width, height) in [(64, 48), (800, 480)] {
            // Includes the breathing extremes of the logo.
            for t in [0, 1, 31, 32, 63, 64, 95, 96, 255, 1_000_000] {
                let a = render(mode, t, width, height, width);
                let again = render(mode, t, width, height, width);
                assert_eq!((&a.y, &a.uv), (&again.y, &again.uv), "{mode:?} frame {t}");
                let next = render(mode, t + 1, width, height, width);
                assert!(a.y != next.y || a.uv != next.uv, "{mode:?} frame {t} {width}x{height}");
            }
        }
    }
}

#[test]
fn stride_does_not_change_the_picture() {
    for mode in ACTIVE {
        let tight = render(mode, 9, 64, 48, 64);
        let padded = render(mode, 9, 64, 48, 96);
        for (a, b) in [(&tight.y, &padded.y), (&tight.uv, &padded.uv)] {
            assert!(a.chunks(64).eq(b.chunks(96).map(|row| &row[..64])), "{mode:?}");
        }
    }
}

#[test]
fn pixels_stay_in_bt601_limited_range() {
    for mode in ACTIVE {
        for t in (0..256).step_by(17) {
            let p = render(mode, t, 320, 240, 320);
            assert!(p.y.iter().all(|y| (16..=235).contains(y)), "{mode:?} luma");
            assert!(p.uv.iter().all(|c| (16..=240).contains(c)), "{mode:?} chroma");
        }
    }
}
