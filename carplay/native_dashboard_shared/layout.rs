// One normalized geometry model for renderer and input. All coordinates half-open.
use super::menu::Page;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}
impl Rect {
    pub const fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.w && y - self.y < self.h
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Row(usize),
    Back,
}
pub const ROWS: [Rect; 3] = [
    Rect {
        x: 60,
        y: 240,
        w: 880,
        h: 176,
    },
    Rect {
        x: 60,
        y: 440,
        w: 880,
        h: 176,
    },
    Rect {
        x: 60,
        y: 640,
        w: 880,
        h: 176,
    },
];
pub const BACK: Rect = Rect {
    x: 60,
    y: 780,
    w: 880,
    h: 180,
};
pub fn hit(page: Page, x: u16, y: u16) -> Option<Target> {
    match page {
        Page::Home => ROWS.iter().position(|r| r.contains(x, y)).map(Target::Row),
        _ => BACK.contains(x, y).then_some(Target::Back),
    }
}
// Map pixels only inside the negotiated stable rectangle, never clamp to an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}
impl Geometry {
    pub fn new(display_w: u32, display_h: u32, x: u32, y: u32, w: u32, h: u32) -> Option<Self> {
        if w == 0 || h == 0 || x.checked_add(w)? > display_w || y.checked_add(h)? > display_h {
            return None;
        }
        Some(Self { x, y, w, h })
    }
    pub fn fits(self, width: u32, height: u32) -> bool {
        self.x.checked_add(self.w).is_some_and(|x| x <= width) && self.y.checked_add(self.h).is_some_and(|y| y <= height)
    }
    pub fn normalize(self, x: u32, y: u32) -> Option<(u16, u16)> {
        let dx = x.checked_sub(self.x)?;
        let dy = y.checked_sub(self.y)?;
        if dx >= self.w || dy >= self.h {
            return None;
        }
        Some((
            (u64::from(dx) * 1000 / u64::from(self.w)) as u16,
            (u64::from(dy) * 1000 / u64::from(self.h)) as u16,
        ))
    }
    // Inverse half-open bounds using ceil division, so pixel hit and drawn edges agree.
    pub fn pixels(self, r: Rect) -> Option<(u32, u32, u32, u32)> {
        let end_x = u32::from(r.x) + u32::from(r.w);
        let end_y = u32::from(r.y) + u32::from(r.h);
        if r.w == 0 || r.h == 0 || end_x > 1000 || end_y > 1000 {
            return None;
        }
        let sx = |n: u32| (u64::from(n) * u64::from(self.w)).div_ceil(1000) as u32;
        let sy = |n: u32| (u64::from(n) * u64::from(self.h)).div_ceil(1000) as u32;
        let a = sx(u32::from(r.x));
        let b = sy(u32::from(r.y));
        let w = sx(end_x) - a;
        let h = sy(end_y) - b;
        (w > 0 && h > 0).then_some((self.x + a, self.y + b, w, h))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry_rejects_outside_and_overflow() {
        assert!(Geometry::new(800, 480, 0, 0, 0, 1).is_none());
        assert!(Geometry::new(u32::MAX, 480, u32::MAX, 0, 1, 1).is_none());
        let g = Geometry::new(800, 480, 20, 10, 760, 460).unwrap();
        assert_eq!(g.normalize(20, 10), Some((0, 0)));
        assert_eq!(g.normalize(780, 10), None);
        assert_eq!(g.normalize(19, 10), None);
        assert_eq!(g.normalize(20, 470), None);
        assert_eq!(g.normalize(779, 469), Some((998, 997)));
    }
    #[test]
    fn painted_and_hit_edges_match_on_odd_sizes() {
        for (w, h) in [(800, 480), (1023, 599), (37, 29), (1, 1)] {
            let g = Geometry::new(w + 8, h + 4, 3, 2, w, h).unwrap();
            for row in ROWS {
                let bounds = g.pixels(row);
                for y in 2..h + 2 {
                    for x in 3..w + 3 {
                        let (nx, ny) = g.normalize(x, y).unwrap();
                        let painted = bounds.is_some_and(|(a, b, c, d)| x >= a && x - a < c && y >= b && y - b < d);
                        assert_eq!(painted, row.contains(nx, ny));
                    }
                }
            }
        }
    }
}
