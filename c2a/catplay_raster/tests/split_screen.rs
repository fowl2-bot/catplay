use catplay_raster::split_screen::*;

fn config(mode: &str, widgets: &str) -> SplitConfig {
    SplitConfig::parse(mode, widgets)
}

fn all(mode: &str) -> SplitConfig {
    config(mode, "clock,connection,audio,media,network")
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> SplitRect {
    SplitRect { x, y, width, height }
}

#[test]
fn common_resolutions_have_exact_rectangles() {
    for (w, h, side_w, bottom_h) in [(800, 480, 200, 120), (1280, 720, 320, 180), (1920, 720, 480, 180)] {
        let side = SplitLayout::compute(&all("side"), w, h);
        assert_eq!(side.mode(), LayoutMode::SideWidgets);
        assert_eq!(side.fullscreen_reason(), None);
        assert_eq!(side.carplay_rect(), rect(0, 0, w - side_w, h));
        assert_eq!(side.strip_rect(), Some(rect(w - side_w, 0, side_w, h)));

        let bottom = SplitLayout::compute(&all("bottom"), w, h);
        assert_eq!(bottom.mode(), LayoutMode::BottomWidgets);
        assert_eq!(bottom.carplay_rect(), rect(0, 0, w, h - bottom_h));
        assert_eq!(bottom.strip_rect(), Some(rect(0, h - bottom_h, w, bottom_h)));
    }
    let side = SplitLayout::compute(&all("side"), 800, 480);
    let cells: Vec<_> = side.widget_rects().iter().map(|w| w.rect).collect();
    assert_eq!(
        cells,
        (0..5)
            .map(|i| rect(600, i * 96, 200, 96))
            .collect::<Vec<_>>()
    );
    let bottom = SplitLayout::compute(&all("bottom"), 800, 480);
    let cells: Vec<_> = bottom.widget_rects().iter().map(|w| w.rect).collect();
    assert_eq!(
        cells,
        (0..5)
            .map(|i| rect(i * 160, 360, 160, 120))
            .collect::<Vec<_>>()
    );
}

#[test]
fn fallbacks_cover_the_whole_display() {
    use FullscreenReason::*;
    for (cfg, w, h, reason) in [
        (all("off"), 800, 480, Disabled),
        (config("side", ""), 800, 480, NoWidgets),
        (all("side"), 320, 240, TooSmall),
        (all("bottom"), 320, 240, TooSmall),
        (all("side"), 638, 480, TooSmall),
        (all("bottom"), 800, 424, TooSmall),
        (all("side"), 2, 2, TooSmall),
        (all("side"), 0, 0, UnsupportedDisplay),
        (all("side"), 801, 480, UnsupportedDisplay),
        (all("bottom"), 800, 481, UnsupportedDisplay),
        (all("side"), MAX_DIMENSION + 2, 480, UnsupportedDisplay),
        (all("bottom"), u32::MAX, u32::MAX, UnsupportedDisplay),
    ] {
        let layout = SplitLayout::compute(&cfg, w, h);
        assert_eq!(layout.mode(), LayoutMode::Fullscreen, "{w}x{h}");
        assert_eq!(layout.fullscreen_reason(), Some(reason), "{w}x{h}");
        assert_eq!(layout.carplay_rect(), rect(0, 0, w, h));
        assert_eq!(layout.strip_rect(), None);
        assert!(layout.widget_rects().is_empty());
    }
    // Smallest widths and heights that still split.
    assert_eq!(SplitLayout::compute(&all("side"), 640, 480).mode(), LayoutMode::SideWidgets);
    assert_eq!(SplitLayout::compute(&all("bottom"), 800, 426).mode(), LayoutMode::BottomWidgets);
}

#[test]
fn every_split_is_even_bounded_and_tiles_the_display() {
    let widths = (0..=2400).step_by(14).chain([MAX_DIMENSION]);
    for w in widths {
        for h in (0..=1600).step_by(18).chain([MAX_DIMENSION]) {
            for count in 1..=MAX_WIDGETS {
                for mode in [SplitMode::Side, SplitMode::Bottom] {
                    let cfg = SplitConfig {
                        strip: None,
                        mode,
                        widgets: WidgetId::ALL.into_iter().take(count).collect(),
                    };
                    let layout = SplitLayout::compute(&cfg, w, h);
                    let Some(strip) = layout.strip_rect() else {
                        continue;
                    };
                    let carplay = layout.carplay_rect();
                    assert!(carplay.width >= MIN_CARPLAY_WIDTH && carplay.height >= MIN_CARPLAY_HEIGHT);
                    let area = |r: SplitRect| u64::from(r.width) * u64::from(r.height);
                    assert_eq!(area(carplay) + area(strip), u64::from(w) * u64::from(h));
                    let mut next = if mode == SplitMode::Side { strip.y } else { strip.x };
                    for cell in layout.widget_rects().iter().map(|w| w.rect) {
                        assert!(cell.x % 2 == 0 && cell.y % 2 == 0 && cell.width % 2 == 0 && cell.height % 2 == 0);
                        if mode == SplitMode::Side {
                            assert_eq!((cell.x, cell.y, cell.width), (strip.x, next, strip.width));
                            assert!(cell.height >= MIN_SIDE_CELL_HEIGHT);
                            next += cell.height;
                        } else {
                            assert_eq!((cell.x, cell.y, cell.height), (next, strip.y, strip.height));
                            assert!(cell.width >= MIN_BOTTOM_CELL_WIDTH);
                            next += cell.width;
                        }
                    }
                    assert_eq!(next, if mode == SplitMode::Side { h } else { w });
                }
            }
        }
    }
}

#[test]
fn widget_order_is_kept_deduplicated_and_bounded() {
    let cfg = config("side", " media, clock ,media,,clock,network,");
    assert_eq!(cfg.widgets.as_slice(), [WidgetId::Media, WidgetId::Clock, WidgetId::Network]);
    assert_eq!(cfg.widgets.to_string(), "media,clock,network");
    assert_eq!(config("side", &cfg.widgets.to_string()), cfg);

    let repeated: WidgetList = WidgetId::ALL.into_iter().cycle().take(100).collect();
    assert_eq!(repeated.as_slice(), WidgetId::ALL);

    // Too many for the display: the first listed survive.
    let narrow = SplitLayout::compute(&config("bottom", "network,media,audio,connection,clock"), 480, 480);
    let ids: Vec<_> = narrow.widget_rects().iter().map(|w| w.id).collect();
    assert_eq!(ids, [WidgetId::Network, WidgetId::Media, WidgetId::Audio, WidgetId::Connection]);
}

#[test]
fn malformed_config_disables_split() {
    let long = "clock,".repeat(30);
    for (mode, widgets, error) in [
        ("", "clock", ConfigError::UnknownMode),
        ("SIDE", "clock", ConfigError::UnknownMode),
        ("dual", "clock", ConfigError::UnknownMode),
        ("side", "clock,phone2", ConfigError::UnknownWidget),
        ("side", "clock;media", ConfigError::UnknownWidget),
        ("side", "clock\0", ConfigError::UnknownWidget),
        ("side", long.as_str(), ConfigError::WidgetsTooLong),
    ] {
        assert_eq!(SplitConfig::try_parse(mode, widgets), Err(error));
        assert_eq!(config(mode, widgets), SplitConfig::default());
    }
    for mode in [SplitMode::Off, SplitMode::Side, SplitMode::Bottom] {
        assert_eq!(SplitMode::parse(mode.as_str()), Some(mode));
    }
}

#[test]
fn hit_boundaries_are_half_open() {
    let side = SplitLayout::compute(&all("side"), 800, 480);
    assert_eq!(side.hit(0, 0), Hit::CarPlay { x: 0, y: 0 });
    assert_eq!(side.hit(599, 479), Hit::CarPlay { x: 599, y: 479 });
    let widget = |id, x, y| Hit::Widget { id, x, y };
    assert_eq!(side.hit(600, 0), widget(WidgetId::Clock, 0, 0));
    assert_eq!(side.hit(799, 95), widget(WidgetId::Clock, 199, 95));
    assert_eq!(side.hit(600, 96), widget(WidgetId::Connection, 0, 0));
    for (x, y) in [(800, 0), (0, 480), (u32::MAX, u32::MAX)] {
        assert_eq!(side.hit(x, y), Hit::Outside);
    }
    let bottom = SplitLayout::compute(&all("bottom"), 800, 480);
    assert_eq!(bottom.hit(799, 359), Hit::CarPlay { x: 799, y: 359 });
    assert_eq!(bottom.hit(0, 360), widget(WidgetId::Clock, 0, 0));
}

#[test]
fn a_contact_stays_with_its_first_target() {
    let mut screen = SplitScreen::new(all("side"), 800, 480);
    let carplay = |x, y, pressed| Touch::CarPlay { x, y, pressed };
    assert_eq!(screen.touch(10, 20, true), carplay(10, 20, true));
    assert_eq!(screen.touch(700, 30, true), carplay(599, 30, true));
    assert_eq!(screen.touch(700, 30, false), carplay(599, 30, false));
    assert_eq!(screen.touch(700, 30, false), Touch::Ignored);

    let clock = |x, y, pressed| Touch::Widget {
        id: WidgetId::Clock,
        x,
        y,
        pressed,
        cancelled: false,
    };
    assert_eq!(screen.touch(610, 10, true), clock(10, 10, true));
    assert_eq!(screen.touch(5, 300, true), clock(0, 95, true));
    assert_eq!(screen.touch(5, 300, false), clock(0, 95, false));

    // A contact that starts outside never slides into CarPlay.
    assert_eq!(screen.touch(900, 10, true), Touch::Ignored);
    assert_eq!(screen.touch(10, 10, true), Touch::Ignored);
    assert_eq!(screen.touch(10, 10, false), Touch::Ignored);
    assert_eq!(screen.touch(10, 10, true), carplay(10, 10, true));
}

#[test]
fn layout_changes_and_faults_release_held_contacts() {
    let mut screen = SplitScreen::new(all("side"), 800, 480);
    screen.touch(10, 20, true);
    assert_eq!(screen.set_config(all("side")), None);
    assert_eq!(
        screen.report_fault(),
        Some(Touch::CarPlay {
            x: 10,
            y: 20,
            pressed: false
        })
    );
    assert_eq!(screen.layout().fullscreen_reason(), Some(FullscreenReason::Fault));
    assert_eq!(screen.layout().carplay_rect(), rect(0, 0, 800, 480));
    // The finger is still down; it is dead until lifted.
    assert_eq!(screen.touch(10, 20, true), Touch::Ignored);
    assert_eq!(screen.set_display(1280, 720), None);
    assert_eq!(screen.layout().mode(), LayoutMode::Fullscreen);
    assert_eq!(screen.touch(10, 20, false), Touch::Ignored);

    assert_eq!(screen.clear_fault(), None);
    assert_eq!(screen.layout().mode(), LayoutMode::SideWidgets);
    screen.touch(1000, 5, true);
    assert_eq!(
        screen.set_config(all("off")),
        Some(Touch::Widget {
            id: WidgetId::Clock,
            x: 40,
            y: 5,
            pressed: false,
            cancelled: true
        })
    );
    assert_eq!(screen.config().mode, SplitMode::Off);
}

#[test]
fn widget_only_changes_keep_a_carplay_contact() {
    let mut screen = SplitScreen::new(all("side"), 800, 480);
    screen.touch(10, 20, true);
    assert_eq!(screen.set_config(SplitConfig::parse("side", "audio")), None);
    assert_eq!(
        screen.touch(30, 40, false),
        Touch::CarPlay {
            x: 30,
            y: 40,
            pressed: false
        }
    );
}
