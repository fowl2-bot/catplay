use catplay_raster::layout_designer::*;
use catplay_raster::split_screen::*;

const DISPLAYS: [(u32, u32); 3] = [(800, 480), (1920, 720), (2560, 1600)];

/// `viewport + strip == display`: no gap, no overlap, everything even.
fn check(layout: &SplitLayout, width: u32, height: u32) {
    let carplay = layout.carplay_rect();
    let mut rects = vec![carplay];
    rects.extend(layout.strip_rect());
    for r in &rects {
        assert!([r.x, r.y, r.width, r.height].iter().all(|n| n % 2 == 0), "{r:?}");
        assert!(r.x + r.width <= width && r.y + r.height <= height, "{r:?}");
    }
    let area: u64 = rects.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
    assert_eq!(area, u64::from(width) * u64::from(height));
    if let Some(s) = layout.strip_rect() {
        assert!(
            carplay.x + carplay.width <= s.x || s.x + s.width <= carplay.x || carplay.y + carplay.height <= s.y,
            "overlap {carplay:?} {s:?}"
        );
        assert!(carplay.width >= MIN_CARPLAY_WIDTH && carplay.height >= MIN_CARPLAY_HEIGHT);
    }
}

fn open(width: u32, height: u32) -> LayoutDesigner {
    LayoutDesigner::new(SplitConfig::default(), width, height)
}

#[test]
fn presets_place_the_viewport_and_tile_every_display() {
    for (w, h) in DISPLAYS {
        for preset in Preset::ALL {
            let mut d = open(w, h);
            d.act(Action::Preset(preset));
            assert_eq!(d.preset(), preset, "{w}x{h}");
            let layout = d.layout();
            check(&layout, w, h);
            let c = layout.carplay_rect();
            match preset {
                Preset::Fullscreen => assert_eq!(layout.strip_rect(), None),
                Preset::WidgetsRight => assert_eq!((c.x, c.y, c.height), (0, 0, h)),
                Preset::WidgetsLeft => assert_eq!((c.x + c.width, c.y, c.height), (w, 0, h)),
                Preset::BottomStrip => assert_eq!((c.x, c.y, c.width), (0, 0, w)),
            }
        }
    }
    let mut d = open(800, 480);
    d.act(Action::Preset(Preset::WidgetsLeft));
    let c = d.layout().carplay_rect();
    assert_eq!((c.x, c.width, c.height), (200, 600, 480));
}

#[test]
fn resizing_steps_evenly_and_clamps_at_both_ends() {
    for (w, h) in DISPLAYS {
        for preset in &Preset::ALL[1..] {
            let mut d = open(w, h);
            d.act(Action::Preset(*preset));
            let range = StripRange::of(preset.mode(), w, h).unwrap();
            let thickness = |d: &LayoutDesigner| {
                let s = d.layout().strip_rect().unwrap();
                if *preset == Preset::BottomStrip { s.height } else { s.width }
            };
            for (action, end) in [(Action::Grow, range.min), (Action::Shrink, range.max), (Action::Grow, range.min)] {
                let mut steps = 0;
                while d.available(action) {
                    let before = thickness(&d);
                    d.act(action);
                    check(&d.layout(), w, h);
                    let after = thickness(&d);
                    assert!(before.abs_diff(after) <= RESIZE_STEP);
                    assert_eq!(action == Action::Grow, after < before);
                    steps += 1;
                    assert!(steps < 100);
                }
                assert_eq!(thickness(&d), end, "{w}x{h} {preset:?} {action:?}");
                d.act(action);
                assert_eq!(thickness(&d), end);
            }
        }
    }
    let side = StripRange::of(SplitMode::Side, 800, 480).unwrap();
    assert_eq!((side.min, side.default, side.max), (160, 200, 320));
    let bottom = StripRange::of(SplitMode::Bottom, 800, 480).unwrap();
    assert_eq!((bottom.min, bottom.default, bottom.max), (96, 120, 160));
}

#[test]
fn strip_max_scales_to_half_the_display_and_default_presets_can_shrink() {
    // (width, height, side (default, max), bottom (default, max))
    for (w, h, side, bottom) in [
        (800, 480, (200, 320), (120, 160)),
        (1920, 720, (480, 960), (180, 360)),
        (2560, 1600, (480, 1280), (240, 800)),
    ] {
        for (preset, (default, max)) in [
            (Preset::WidgetsRight, side),
            (Preset::WidgetsLeft, side),
            (Preset::BottomStrip, bottom),
        ] {
            let range = StripRange::of(preset.mode(), w, h).unwrap();
            assert_eq!((range.default, range.max), (default, max), "{w}x{h} {preset:?}");
            let mut d = open(w, h);
            d.act(Action::Preset(preset));
            assert!(d.available(Action::Shrink), "{w}x{h} {preset:?}");
        }
    }
    // An odd half stays even.
    assert_eq!(StripRange::of(SplitMode::Side, 1924, 720).unwrap().max, 962);
    assert_eq!(StripRange::of(SplitMode::Side, 1922, 720).unwrap().max, 960);
    assert_eq!(StripRange::of(SplitMode::Bottom, 1920, 722).unwrap().max, 360);
}

#[test]
fn swap_side_cycles_and_keeps_the_side_width() {
    let mut d = open(800, 480);
    assert!(!d.available(Action::SwapSide) && !d.available(Action::Grow) && !d.available(Action::Shrink));
    d.act(Action::Preset(Preset::WidgetsRight));
    d.act(Action::Shrink);
    d.act(Action::SwapSide);
    assert_eq!(d.preset(), Preset::WidgetsLeft);
    assert_eq!(d.layout().strip_rect().unwrap().width, 216);
    d.act(Action::SwapSide);
    assert_eq!(d.preset(), Preset::BottomStrip);
    assert_eq!(d.layout().strip_rect().unwrap().height, 120);
    d.act(Action::SwapSide);
    assert_eq!(d.preset(), Preset::WidgetsRight);
}

#[test]
fn reset_and_cancel_keep_the_saved_config_and_apply_emits_the_draft() {
    let saved = SplitConfig {
        strip: Some(176),
        ..SplitConfig::parse("left", "clock,audio")
    };
    let mut d = LayoutDesigner::new(saved, 800, 480);
    d.act(Action::Preset(Preset::BottomStrip));
    d.act(Action::Reset);
    assert_eq!(d.act(Action::Apply), Outcome::Applied(saved));
    d.act(Action::Shrink);
    assert_eq!(d.act(Action::Cancel), Outcome::Cancelled);
    let Outcome::Applied(applied) = d.act(Action::Apply) else {
        panic!("apply");
    };
    assert_eq!(applied.strip, Some(192));
    // Widgets chosen earlier survive; an empty list gets the defaults.
    assert_eq!(applied.widgets, saved.widgets);
    let mut fresh = open(800, 480);
    fresh.act(Action::Preset(Preset::WidgetsRight));
    let Outcome::Applied(applied) = fresh.act(Action::Apply) else {
        panic!("apply");
    };
    assert_eq!(applied.widgets.as_slice(), WidgetId::ALL);
    assert_ne!(SplitLayout::compute(&applied, 800, 480).mode(), LayoutMode::Fullscreen);
}

#[test]
fn unsupported_displays_only_offer_fullscreen() {
    for (w, h) in [(320, 240), (801, 481), (0, 0)] {
        let mut d = open(w, h);
        for preset in &Preset::ALL[1..] {
            assert!(!d.available(Action::Preset(*preset)), "{w}x{h}");
            d.act(Action::Preset(*preset));
        }
        assert_eq!(d.act(Action::Apply), Outcome::Applied(SplitConfig::default()));
    }
}

#[test]
fn explicit_strip_outside_limits_is_fullscreen() {
    for strip in [0, 158, 201, 322, u32::MAX] {
        let config = SplitConfig {
            strip: Some(strip),
            ..SplitConfig::parse("left", "clock")
        };
        let layout = SplitLayout::compute(&config, 800, 480);
        assert_eq!(layout.fullscreen_reason(), Some(FullscreenReason::InvalidStrip), "{strip}");
        assert_eq!(LayoutDesigner::new(config, 800, 480).preset(), Preset::Fullscreen);
    }
}
