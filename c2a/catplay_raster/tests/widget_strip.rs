use catplay_raster::split_screen::*;
use catplay_raster::widget_strip::*;

const DISPLAYS: [(u32, u32); 3] = [(800, 480), (1920, 720), (2560, 1600)];

fn rect(x: u32, y: u32, width: u32, height: u32) -> SplitRect {
    SplitRect { x, y, width, height }
}

fn strip_for(mode: SplitMode, width: u32, height: u32) -> (SplitRect, SplitRect) {
    let config = SplitConfig {
        mode,
        widgets: WidgetId::ALL.into_iter().collect(),
        strip: None,
    };
    let layout = SplitLayout::compute(&config, width, height);
    (layout.carplay_rect(), layout.strip_rect().expect("split strip"))
}

fn area(r: SplitRect) -> u64 {
    u64::from(r.width) * u64::from(r.height)
}

fn inside(inner: SplitRect, outer: SplitRect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && u64::from(inner.x) + u64::from(inner.width) <= u64::from(outer.x) + u64::from(outer.width)
        && u64::from(inner.y) + u64::from(inner.height) <= u64::from(outer.y) + u64::from(outer.height)
}

fn overlaps(a: SplitRect, b: SplitRect) -> bool {
    let ax2 = u64::from(a.x) + u64::from(a.width);
    let ay2 = u64::from(a.y) + u64::from(a.height);
    let bx2 = u64::from(b.x) + u64::from(b.width);
    let by2 = u64::from(b.y) + u64::from(b.height);
    u64::from(a.x) < bx2 && u64::from(b.x) < ax2 && u64::from(a.y) < by2 && u64::from(b.y) < ay2
}

fn center(r: SplitRect) -> (u32, u32) {
    (r.x + r.width / 2, r.y + r.height / 2)
}

/// Assert the current page is bounded, non-overlapping and tiles the strip.
fn assert_page_valid(pager: &WidgetStripPager, carplay: SplitRect) {
    let strip = pager.strip_rect();
    let pages = pager.page_count();
    let page = pager.page();
    assert!(page < pages);
    assert_eq!(pager.current_page(), page);
    assert_eq!(pager.prev_button_rect().is_some(), pages > 1);
    assert_eq!(pager.next_button_rect().is_some(), pages > 1);
    assert_eq!(pager.indicator_rect().is_some(), pages > 1);

    let start = page * pager.cards_per_page();
    let expected_count = (pager.widgets().len() - start).min(pager.cards_per_page());
    assert_eq!(pager.card_rects().len(), expected_count);
    for (i, card) in pager.card_rects().iter().enumerate() {
        assert_eq!(card.kind, pager.widgets()[start + i]);
        assert!(inside(card.rect, strip), "{card:?} outside {strip:?}");
        assert!(!overlaps(card.rect, carplay), "{card:?} overlaps CarPlay {carplay:?}");
        let (x, y) = center(card.rect);
        assert_eq!(pager.hit_test(x, y), StripHit::Card(card.kind));
    }

    let mut rects: Vec<SplitRect> = pager.card_rects().iter().map(|card| card.rect).collect();
    if let (Some(prev), Some(indicator), Some(next)) = (pager.prev_button_rect(), pager.indicator_rect(), pager.next_button_rect()) {
        for control in [prev, indicator, next] {
            assert!(inside(control, strip), "{control:?} outside {strip:?}");
            assert!(!overlaps(control, carplay), "{control:?} overlaps CarPlay {carplay:?}");
            rects.push(control);
        }
        let (x, y) = center(prev);
        assert_eq!(pager.hit_test(x, y), StripHit::PrevPage);
        let (x, y) = center(next);
        assert_eq!(pager.hit_test(x, y), StripHit::NextPage);
        let (x, y) = center(indicator);
        assert_eq!(pager.hit_test(x, y), StripHit::Outside);
    }
    for i in 0..rects.len() {
        for j in i + 1..rects.len() {
            assert!(!overlaps(rects[i], rects[j]), "overlap {:?} {:?}", rects[i], rects[j]);
        }
    }
    if pages > 0 {
        let total: u64 = rects.iter().map(|r| area(*r)).sum();
        assert_eq!(total, area(strip), "page {page} does not tile {strip:?}");
    }

    let (cx, cy) = center(carplay);
    assert_eq!(pager.hit_test(cx, cy), StripHit::Outside);
    if let Some(focused) = pager.focused_rect() {
        assert!(pager.card_rects().iter().any(|card| card.rect == focused));
    }
}

#[test]
fn all_nine_widgets_paginate_across_modes_and_displays() {
    for (width, height) in DISPLAYS {
        for mode in [SplitMode::Side, SplitMode::Left, SplitMode::Bottom] {
            let (carplay, strip) = strip_for(mode, width, height);
            let mut pager = WidgetStripPager::new(mode, strip, &WidgetKind::ALL);
            let vertical = matches!(mode, SplitMode::Side | SplitMode::Left);
            let expected_cards_per_page = match (vertical, width) {
                (true, 800) => 2,
                (true, 1920) => 4,
                (true, 2560) => 5,
                (false, 800) => 3,
                (false, _) => 5,
                _ => unreachable!(),
            };
            assert_eq!(pager.mode(), mode);
            assert_eq!(pager.strip_rect(), strip);
            assert_eq!(pager.widgets(), &WidgetKind::ALL);
            assert_eq!(pager.cards_per_page(), expected_cards_per_page, "{mode:?} {width}x{height}");
            let readable = if width == 800 { 2..=3 } else { 4..=5 };
            assert!(readable.contains(&pager.cards_per_page()), "{mode:?} {width}x{height}");
            assert!(pager.page_count() > 1);
            assert_eq!(pager.page_count(), WidgetKind::ALL.len().div_ceil(pager.cards_per_page()));

            let mut seen = Vec::new();
            for page in 0..pager.page_count() {
                assert_eq!(pager.page(), page);
                assert_page_valid(&pager, carplay);
                seen.extend(pager.card_rects().iter().map(|card| card.kind));
                if page + 1 < pager.page_count() {
                    assert_eq!(pager.next_page(), page + 1);
                }
            }
            assert_eq!(seen, WidgetKind::ALL.to_vec(), "{mode:?} {width}x{height}");

            // Page navigation wraps cleanly in both directions.
            assert_eq!(pager.next_page(), 0);
            assert_eq!(pager.prev_page(), pager.page_count() - 1);
            assert_page_valid(&pager, carplay);
            assert_eq!(pager.set_page(usize::MAX), pager.page_count() - 1);
            assert_eq!(pager.set_page(0), 0);
        }
    }
}

#[test]
fn exact_rectangles_for_side_and_bottom_paging() {
    let side = WidgetStripPager::new(SplitMode::Side, rect(600, 0, 200, 480), &WidgetKind::ALL);
    assert_eq!(side.cards_per_page(), 2);
    assert_eq!(side.page_count(), 5);
    assert_eq!(
        side.card_rects(),
        &[
            CardRect {
                kind: WidgetKind::Clock,
                rect: rect(600, 0, 200, 216),
            },
            CardRect {
                kind: WidgetKind::Link,
                rect: rect(600, 216, 200, 216),
            },
        ]
    );
    assert_eq!(side.prev_button_rect(), Some(rect(600, 432, 66, 48)));
    assert_eq!(side.indicator_rect(), Some(rect(666, 432, 67, 48)));
    assert_eq!(side.next_button_rect(), Some(rect(733, 432, 67, 48)));

    let bottom = WidgetStripPager::new(SplitMode::Bottom, rect(0, 360, 800, 120), &WidgetKind::ALL);
    assert_eq!(bottom.cards_per_page(), 3);
    assert_eq!(bottom.page_count(), 3);
    assert_eq!(
        bottom.card_rects(),
        &[
            CardRect {
                kind: WidgetKind::Clock,
                rect: rect(0, 360, 250, 120),
            },
            CardRect {
                kind: WidgetKind::Link,
                rect: rect(250, 360, 251, 120),
            },
            CardRect {
                kind: WidgetKind::Audio,
                rect: rect(501, 360, 251, 120),
            },
        ]
    );
    assert_eq!(bottom.prev_button_rect(), Some(rect(752, 360, 48, 40)));
    assert_eq!(bottom.indicator_rect(), Some(rect(752, 400, 48, 40)));
    assert_eq!(bottom.next_button_rect(), Some(rect(752, 440, 48, 40)));
}

#[test]
fn rotary_focus_auto_pages_and_wraps() {
    let mut pager = WidgetStripPager::new(SplitMode::Side, rect(600, 0, 200, 480), &WidgetKind::ALL);
    assert_eq!(pager.cards_per_page(), 2);
    assert_eq!(pager.focused(), Some(WidgetKind::Clock));
    assert_eq!(pager.focused_index(), Some(0));
    assert_eq!(pager.page(), 0);

    let forward = [
        (WidgetKind::Link, 0),
        (WidgetKind::Audio, 1),
        (WidgetKind::Media, 1),
        (WidgetKind::Network, 2),
        (WidgetKind::Call, 2),
        (WidgetKind::Route, 3),
        (WidgetKind::Battery, 3),
        (WidgetKind::Vehicle, 4),
        (WidgetKind::Clock, 0),
    ];
    for (kind, page) in forward {
        assert_eq!(pager.focus_next(), Some(kind));
        assert_eq!(pager.page(), page);
        assert_eq!(pager.focused(), Some(kind));
        let focused_rect = pager.focused_rect().expect("focused card is visible");
        assert!(
            pager
                .card_rects()
                .iter()
                .any(|card| card.kind == kind && card.rect == focused_rect)
        );
    }

    // From the first widget, previous wraps to the last page and widget.
    assert_eq!(pager.focus_prev(), Some(WidgetKind::Vehicle));
    assert_eq!(pager.page(), 4);
    assert_eq!(pager.focused_index(), Some(8));
    let focused_rect = pager.focused_rect().expect("focused card is visible");
    assert!(
        pager
            .card_rects()
            .iter()
            .any(|card| card.kind == WidgetKind::Vehicle && card.rect == focused_rect)
    );
    assert_eq!(pager.focus_prev(), Some(WidgetKind::Battery));
    assert_eq!(pager.page(), 3);
    assert_eq!(pager.focus_prev(), Some(WidgetKind::Route));
    assert_eq!(pager.page(), 3);
    assert_eq!(pager.focus_prev(), Some(WidgetKind::Call));
    assert_eq!(pager.page(), 2);

    // A full forward cycle returns to the same widget and page.
    for _ in 0..WidgetKind::ALL.len() {
        assert!(pager.focus_next().is_some());
    }
    assert_eq!(pager.focused(), Some(WidgetKind::Call));
    assert_eq!(pager.page(), 2);

    // Bottom strips auto-page at their own card count.
    let mut bottom = WidgetStripPager::new(SplitMode::Bottom, rect(0, 360, 800, 120), &WidgetKind::ALL);
    assert_eq!(bottom.cards_per_page(), 3);
    assert_eq!(bottom.focus_next(), Some(WidgetKind::Link));
    assert_eq!(bottom.page(), 0);
    assert_eq!(bottom.focus_next(), Some(WidgetKind::Audio));
    assert_eq!(bottom.page(), 0);
    assert_eq!(bottom.focus_next(), Some(WidgetKind::Media));
    assert_eq!(bottom.page(), 1);
    assert_eq!(bottom.focused_rect(), Some(rect(0, 360, 250, 120)));
}

#[test]
fn touch_hit_testing_and_page_controls() {
    let strip = rect(600, 0, 200, 480);
    let mut pager = WidgetStripPager::new(SplitMode::Side, strip, &WidgetKind::ALL);

    for card in pager.card_rects() {
        assert_eq!(pager.hit_test(card.rect.x, card.rect.y), StripHit::Card(card.kind));
        let (x, y) = center(card.rect);
        assert_eq!(pager.hit_test(x, y), StripHit::Card(card.kind));
        assert_eq!(
            pager.hit_test(card.rect.x + card.rect.width - 1, card.rect.y + card.rect.height - 1),
            StripHit::Card(card.kind)
        );
    }
    assert_eq!(pager.hit_test(599, 100), StripHit::Outside);
    assert_eq!(pager.hit_test(800, 100), StripHit::Outside);
    assert_eq!(pager.hit_test(600, 480), StripHit::Outside);
    assert_eq!(pager.hit_test(100, 100), StripHit::Outside);

    let next = pager.next_button_rect().unwrap();
    let prev = pager.prev_button_rect().unwrap();
    let indicator = pager.indicator_rect().unwrap();
    assert_eq!(pager.hit_test(center(next).0, center(next).1), StripHit::NextPage);
    assert_eq!(pager.hit_test(center(prev).0, center(prev).1), StripHit::PrevPage);
    assert_eq!(pager.hit_test(center(indicator).0, center(indicator).1), StripHit::Outside);

    pager.next_page();
    assert_eq!(pager.page(), 1);
    assert_eq!(pager.card_rects()[0].kind, WidgetKind::Audio);
    assert_eq!(pager.card_rects()[1].kind, WidgetKind::Media);
    let (x, y) = center(pager.card_rects()[1].rect);
    assert_eq!(pager.hit_test(x, y), StripHit::Card(WidgetKind::Media));

    pager.set_page(0);
    pager.prev_page();
    assert_eq!(pager.page(), 4);
    assert_eq!(pager.card_rects().len(), 1);
    assert_eq!(pager.card_rects()[0].kind, WidgetKind::Vehicle);
    pager.next_page();
    assert_eq!(pager.page(), 0);

    // Clamping an out-of-range page keeps focus on that page.
    pager.set_page(99);
    assert_eq!(pager.page(), 4);
    assert_eq!(pager.focused(), Some(WidgetKind::Vehicle));
    assert_eq!(pager.focused_rect(), Some(rect(600, 0, 200, 432)));
}

#[test]
fn single_page_has_no_controls() {
    let strip = rect(600, 0, 200, 480);
    let mut pager = WidgetStripPager::new(SplitMode::Side, strip, &[WidgetKind::Clock, WidgetKind::Link]);
    assert_eq!(pager.cards_per_page(), 3);
    assert_eq!(pager.page_count(), 1);
    assert_eq!(pager.prev_button_rect(), None);
    assert_eq!(pager.next_button_rect(), None);
    assert_eq!(pager.indicator_rect(), None);
    assert_eq!(
        pager.card_rects(),
        &[
            CardRect {
                kind: WidgetKind::Clock,
                rect: rect(600, 0, 200, 240),
            },
            CardRect {
                kind: WidgetKind::Link,
                rect: rect(600, 240, 200, 240),
            },
        ]
    );
    assert_eq!(pager.next_page(), 0);
    assert_eq!(pager.prev_page(), 0);
    assert_eq!(pager.focus_next(), Some(WidgetKind::Link));
    assert_eq!(pager.page(), 0);
    assert_eq!(pager.focus_next(), Some(WidgetKind::Clock));
    assert_eq!(pager.focus_prev(), Some(WidgetKind::Link));
    let (x, y) = center(pager.card_rects()[1].rect);
    assert_eq!(pager.hit_test(x, y), StripHit::Card(WidgetKind::Link));
}

#[test]
fn empty_and_tiny_rects_never_panic() {
    let rects = [
        rect(0, 0, 0, 0),
        rect(0, 0, 1, 1),
        rect(5, 5, 10, 10),
        rect(0, 0, 95, 480),
        rect(0, 0, 200, 159),
        rect(0, 0, 239, 120),
        rect(0, 0, 800, 63),
        rect(0, 0, 200, 200),
        rect(0, 0, 200, 207),
        rect(0, 0, 200, 208),
    ];
    let empty: &[WidgetKind] = &[];
    let single = [WidgetKind::Battery];
    for mode in [SplitMode::Off, SplitMode::Side, SplitMode::Left, SplitMode::Bottom] {
        for strip in rects {
            for widgets in [empty, &WidgetKind::ALL[..], &single[..]] {
                let mut pager = WidgetStripPager::new(mode, strip, widgets);
                assert_eq!(pager.prev_button_rect().is_some(), pager.page_count() > 1);
                assert_eq!(pager.next_button_rect().is_some(), pager.page_count() > 1);
                assert_eq!(pager.indicator_rect().is_some(), pager.page_count() > 1);
                if pager.page_count() > 0 {
                    assert!(pager.page() < pager.page_count());
                    assert!(pager.cards_per_page() >= 1);
                    assert!(pager.cards_per_page() <= MAX_CARDS_PER_PAGE);
                    for card in pager.card_rects() {
                        assert!(inside(card.rect, strip));
                    }
                }
                let _ = pager.hit_test(0, 0);
                let _ = pager.hit_test(strip.x, strip.y);
                let _ = pager.hit_test(strip.x.saturating_add(strip.width), strip.y.saturating_add(strip.height));
                pager.next_page();
                pager.prev_page();
                pager.set_page(usize::MAX);
                pager.focus_next();
                pager.focus_prev();
                assert!(pager.page() < pager.page_count().max(1));
            }
        }
    }

    let mut empty_pager = WidgetStripPager::new(SplitMode::Side, rect(600, 0, 200, 480), &[]);
    assert_eq!(empty_pager.cards_per_page(), 0);
    assert_eq!(empty_pager.page_count(), 0);
    assert_eq!(empty_pager.page(), 0);
    assert!(empty_pager.card_rects().is_empty());
    assert_eq!(empty_pager.focused(), None);
    assert_eq!(empty_pager.focused_index(), None);
    assert_eq!(empty_pager.focused_rect(), None);
    assert_eq!(empty_pager.hit_test(650, 100), StripHit::Outside);
    assert_eq!(empty_pager.next_page(), 0);
    assert_eq!(empty_pager.prev_page(), 0);
    assert_eq!(empty_pager.set_page(5), 0);
    assert_eq!(empty_pager.focus_next(), None);
    assert_eq!(empty_pager.focus_prev(), None);

    let off = WidgetStripPager::new(SplitMode::Off, rect(0, 0, 800, 480), &WidgetKind::ALL);
    assert_eq!(off.cards_per_page(), 0);
    assert_eq!(off.page_count(), 0);
    assert!(off.card_rects().is_empty());
    assert_eq!(off.prev_button_rect(), None);

    // Paging controls do not fit alongside the minimum card, so nothing shows.
    let cramped = WidgetStripPager::new(SplitMode::Side, rect(600, 0, 200, 200), &WidgetKind::ALL);
    assert_eq!(cramped.cards_per_page(), 0);
    assert_eq!(cramped.page_count(), 0);
    assert!(cramped.card_rects().is_empty());
    assert_eq!(cramped.prev_button_rect(), None);
    assert_eq!(cramped.hit_test(650, 100), StripHit::Outside);

    // Exact minimum for one card on one page.
    let minimum = rect(10, 20, 96, 160);
    let pager = WidgetStripPager::new(SplitMode::Left, minimum, &[WidgetKind::Battery]);
    assert_eq!(pager.cards_per_page(), 1);
    assert_eq!(pager.page_count(), 1);
    assert_eq!(
        pager.card_rects(),
        &[CardRect {
            kind: WidgetKind::Battery,
            rect: minimum,
        }]
    );
    assert_eq!(pager.prev_button_rect(), None);

    // Widget lists are deduplicated, ordered and bounded.
    let input = [
        WidgetKind::Clock,
        WidgetKind::Clock,
        WidgetKind::Link,
        WidgetKind::Audio,
        WidgetKind::Media,
        WidgetKind::Network,
        WidgetKind::Call,
        WidgetKind::Route,
        WidgetKind::Battery,
        WidgetKind::Vehicle,
        WidgetKind::Link,
    ];
    let pager = WidgetStripPager::new(SplitMode::Bottom, rect(0, 360, 800, 120), &input);
    assert_eq!(pager.widgets(), &WidgetKind::ALL);
}

#[test]
fn swept_strip_sizes_stay_bounded_and_non_overlapping() {
    let carplay = rect(0, 0, 16, 22);
    for mode in [SplitMode::Side, SplitMode::Left, SplitMode::Bottom] {
        for width in (0..=900).step_by(37) {
            for height in (0..=600).step_by(43) {
                let strip = rect(17, 23, width, height);
                let mut pager = WidgetStripPager::new(mode, strip, &WidgetKind::ALL);
                for page in 0..pager.page_count() {
                    pager.set_page(page);
                    let mut rects: Vec<SplitRect> = pager.card_rects().iter().map(|card| card.rect).collect();
                    rects.extend(pager.prev_button_rect());
                    rects.extend(pager.indicator_rect());
                    rects.extend(pager.next_button_rect());
                    for r in &rects {
                        assert!(inside(*r, strip), "{mode:?} {width}x{height} {r:?} outside {strip:?}");
                        assert!(!overlaps(*r, carplay));
                    }
                    for i in 0..rects.len() {
                        for j in i + 1..rects.len() {
                            assert!(!overlaps(rects[i], rects[j]));
                        }
                    }
                    if pager.page_count() > 0 {
                        let total: u64 = rects.iter().map(|r| area(*r)).sum();
                        assert_eq!(total, area(strip));
                    }
                }
            }
        }
    }
}

#[test]
fn hit_test_uses_absolute_display_coordinates() {
    let strip = rect(600, 40, 200, 480);
    let pager = WidgetStripPager::new(SplitMode::Side, strip, &[WidgetKind::Clock, WidgetKind::Link]);

    let card = pager.card_rects()[0];
    assert_eq!(card.rect, rect(600, 40, 200, 240));
    assert_eq!(pager.hit_test(700, 160), StripHit::Card(WidgetKind::Clock));
    assert_eq!(pager.hit_test(700, 400), StripHit::Card(WidgetKind::Link));
    // Strip-local coordinates are outside because the strip starts at (600, 40).
    assert_eq!(pager.hit_test(100, 120), StripHit::Outside);
    assert_eq!(pager.hit_test(100, 360), StripHit::Outside);
}

#[test]
fn widget_kind_strings_round_trip() {
    assert_eq!(WidgetKind::ALL.len(), MAX_WIDGET_KINDS);
    for kind in WidgetKind::ALL {
        assert_eq!(WidgetKind::parse(kind.as_str()), Some(kind));
    }
    assert_eq!(WidgetKind::parse("connection"), Some(WidgetKind::Link));
    assert_eq!(WidgetKind::parse("vehicle"), Some(WidgetKind::Vehicle));
    assert_eq!(WidgetKind::Vehicle.as_str(), "vehicle");
    assert_eq!(WidgetKind::parse("unknown"), None);
}
