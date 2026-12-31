//! Procedural idle visuals for the waiting screen.
//!
//! Integer and fixed-point only, no allocation and no I/O. Frames are written to
//! caller-provided linear NV12 planes in BT.601 limited range. A frame depends
//! only on the mode, the frame index and the dimensions.
//!
//! The persisted setting is one string, see [`VisualMode::id`]. Anything unknown
//! parses as [`VisualMode::Off`].

/// Largest accepted frame width.
pub const MAX_WIDTH: usize = 4096;
/// Largest accepted frame height.
pub const MAX_HEIGHT: usize = 2160;
/// Largest accepted row stride in bytes.
pub const MAX_STRIDE: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisualMode {
    #[default]
    Off,
    LogoPulse,
    Plasma,
    Starfield,
    RetroBars,
}

impl VisualMode {
    /// Every mode in menu order.
    pub const ALL: [Self; 5] = [Self::Off, Self::LogoPulse, Self::Plasma, Self::Starfield, Self::RetroBars];

    /// Stable settings value.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::LogoPulse => "logo_pulse",
            Self::Plasma => "plasma",
            Self::Starfield => "starfield",
            Self::RetroBars => "retro_bars",
        }
    }

    /// Menu title.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::LogoPulse => "Logo pulse",
            Self::Plasma => "Plasma",
            Self::Starfield => "Starfield",
            Self::RetroBars => "Retro bars",
        }
    }

    /// One-line menu help.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Off => "Show the static waiting screen",
            Self::LogoPulse => "Breathing CatPlay ring on a dark background",
            Self::Plasma => "Classic demoscene sine interference",
            Self::Starfield => "Stars drifting in three parallax layers",
            Self::RetroBars => "Synthwave sunset over a scrolling horizon grid",
        }
    }

    /// Parse a settings value. Unknown values yield [`VisualMode::Off`].
    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|mode| mode.id() == value)
            .unwrap_or_default()
    }
}

/// Render one frame into linear NV12 planes sharing a byte `stride`.
///
/// Returns `false` without touching the buffers when the caller should show the
/// static waiting screen instead: `mode` is off, a dimension is zero, odd or
/// above its limit, `stride` is shorter than `width` or above [`MAX_STRIDE`], or
/// a plane is too short. The last row of a plane needs no padding. Only the
/// visible `width` bytes of each row are written.
#[must_use]
pub fn render_frame(
    mode: VisualMode,
    frame_idx: u32,
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
) -> bool {
    let valid_axis = |n: usize, max: usize| n != 0 && n <= max && n.is_multiple_of(2);
    if !valid_axis(width, MAX_WIDTH) || !valid_axis(height, MAX_HEIGHT) || stride < width || stride > MAX_STRIDE {
        return false;
    }
    // The limits above keep these far below usize::MAX.
    if dst_y.len() < stride * (height - 1) + width || dst_uv.len() < stride * (height / 2 - 1) + width {
        return false;
    }
    let mut frame = Frame {
        y: dst_y,
        uv: dst_uv,
        width,
        height,
        stride,
    };
    match mode {
        VisualMode::Off => return false,
        VisualMode::LogoPulse => logo_pulse(&mut frame, frame_idx),
        VisualMode::Plasma => plasma(&mut frame, frame_idx),
        VisualMode::Starfield => starfield(&mut frame, frame_idx),
        VisualMode::RetroBars => retro_bars(&mut frame, frame_idx),
    }
    true
}

#[derive(Clone, Copy)]
struct Yuv {
    y: u8,
    u: u8,
    v: u8,
}

/// BT.601 limited range.
const fn yuv(r: i32, g: i32, b: i32) -> Yuv {
    Yuv {
        y: (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8,
        u: (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8,
        v: (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8,
    }
}

/// One period in 256 steps, amplitude 127 (Bhaskara I approximation).
const SINE: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut i = 0;
    while i < 128 {
        let p = (i * (128 - i)) as i32;
        let value = (127 * 16 * p + (5 * 16384 - 4 * p) / 2) / (5 * 16384 - 4 * p);
        table[i] = value as i16;
        table[i + 128] = -value as i16;
        i += 1;
    }
    table
};

fn sine(phase: u32) -> i32 {
    i32::from(SINE[(phase & 255) as usize])
}

/// Linear blend, `t` in `0..=256`.
const fn mix(a: [i32; 3], b: [i32; 3], t: i32) -> [i32; 3] {
    [
        a[0] + (b[0] - a[0]) * t / 256,
        a[1] + (b[1] - a[1]) * t / 256,
        a[2] + (b[2] - a[2]) * t / 256,
    ]
}

const fn rgb(c: [i32; 3]) -> Yuv {
    yuv(c[0], c[1], c[2])
}

/// Validated destination planes, see [`render_frame`].
struct Frame<'a> {
    y: &'a mut [u8],
    uv: &'a mut [u8],
    width: usize,
    height: usize,
    stride: usize,
}

impl Frame<'_> {
    /// Shade every pixel. `row(y)` returns the shader for that row. Chroma is
    /// sampled from the top-left pixel of each 2x2 block.
    fn paint<F: FnMut(usize) -> Yuv>(&mut self, mut row: impl FnMut(usize) -> F) {
        let width = self.width;
        for (y, line) in self.y.chunks_mut(self.stride).take(self.height).enumerate() {
            let mut shade = row(y);
            let mut chroma = if y % 2 == 0 {
                self.uv
                    .chunks_mut(self.stride)
                    .nth(y / 2)
                    .and_then(|line| line.get_mut(..width))
            } else {
                None
            };
            for (x, luma) in line.iter_mut().take(width).enumerate() {
                let color = shade(x);
                *luma = color.y;
                if x % 2 == 0
                    && let Some(pair) = chroma.as_mut().and_then(|c| c.get_mut(x..x + 2))
                {
                    pair.copy_from_slice(&[color.u, color.v]);
                }
            }
        }
    }

    /// Fill a square clipped to the frame, including the chroma blocks it touches.
    fn square(&mut self, left: usize, top: usize, size: usize, color: Yuv) {
        let right = (left + size).min(self.width);
        let bottom = (top + size).min(self.height);
        for y in top..bottom {
            let start = y * self.stride;
            if let Some(line) = self.y.get_mut(start + left..start + right) {
                line.fill(color.y);
            }
            let start = y / 2 * self.stride;
            // `width` is even, so rounding `right` up stays inside the row.
            if let Some(line) = self
                .uv
                .get_mut(start + (left & !1)..start + right.next_multiple_of(2))
            {
                line.as_chunks_mut::<2>().0.fill([color.u, color.v]);
            }
        }
    }
}

/// Emblem intensity to colour: navy background, teal glow, near-white core.
const LOGO_PALETTE: [Yuv; 256] = {
    const BG: [i32; 3] = [6, 8, 20];
    const TEAL: [i32; 3] = [24, 196, 208];
    const CORE: [i32; 3] = [236, 252, 255];
    let mut table = [yuv(0, 0, 0); 256];
    let mut i = 0;
    while i < 256 {
        let level = i as i32;
        table[i] = rgb(if level < 176 {
            mix(BG, TEAL, level * 256 / 176)
        } else {
            mix(TEAL, CORE, (level - 176) * 256 / 79)
        });
        i += 1;
    }
    table
};

/// Ring, cat ears and play triangle that breathe, with a spark orbiting the ring.
///
/// Coordinates are relative to the centre in units of `min(width, height) / 512`.
fn logo_pulse(frame: &mut Frame<'_>, t: u32) {
    let (width, height) = (frame.width as i32, frame.height as i32);
    let size = width.min(height);
    // 128-frame breath. Even phases only, so both extremes are reached.
    let breath = sine(t.wrapping_mul(2));
    let radius = 128 + breath * 6 / 127;
    let glow = 112 + breath * 40 / 127;
    // The spark moves every frame, so consecutive frames always differ.
    let spark_x = sine(t.wrapping_add(64)) * radius / 127;
    let spark_y = sine(t) * radius / 127;

    frame.paint(|y| {
        let dy = (2 * y as i32 + 1 - height) * 256 / size;
        move |x| {
            let dx = (2 * x as i32 + 1 - width) * 256 / size;
            if dx.abs() >= 240 || dy.abs() >= 240 {
                return LOGO_PALETTE[0];
            }
            let distance = (dx * dx + dy * dy).unsigned_abs().isqrt() as i32;
            let edge = (distance - radius).abs();
            let halo = (64 - edge).max(0);
            let mut level = glow * halo * halo / 4096;
            // Ring stroke with a soft four-unit edge.
            level = level.max((11 - edge).clamp(0, 4) * (168 + glow / 2) / 4);

            // Ears: two triangles standing on the upper part of the ring.
            let ear_y = dy + radius * 7 / 8 + 40;
            let ear_x = (dx.abs() - radius * 9 / 16).abs();
            if (0..48).contains(&ear_y) && ear_x * 2 < ear_y && distance > radius {
                level = level.max(168 + glow / 2);
            }

            // Play triangle pointing right.
            if (-36..=52).contains(&dx) && dy.abs() * 88 <= (52 - dx) * 52 {
                level = level.max(184 + glow / 3);
            }

            let (sx, sy) = (dx - spark_x, dy - spark_y);
            let spark = (400 - sx * sx - sy * sy).max(0);
            level = level.max((spark * 255 / 200).min(255));

            LOGO_PALETTE[level.clamp(0, 255) as usize]
        }
    });
}

/// Cyclic palette: three sine waves a third of a period apart.
const PLASMA_PALETTE: [Yuv; 256] = {
    let mut table = [yuv(0, 0, 0); 256];
    let mut i = 0;
    while i < 256 {
        table[i] = yuv(
            120 + SINE[i] as i32 * 7 / 8,
            96 + SINE[(i + 85) & 255] as i32 * 5 / 8,
            136 + SINE[(i + 170) & 255] as i32 * 7 / 8,
        );
        i += 1;
    }
    table
};

fn plasma(frame: &mut Frame<'_>, t: u32) {
    // 16.16 table phase per pixel, so the pattern does not depend on resolution.
    let step_x = (256 << 16) / frame.width as u32;
    let step_y = (256 << 16) / frame.height as u32;
    frame.paint(|y| {
        let v = (y as u32 * step_y) >> 16;
        let vertical = sine(v.wrapping_add(t.wrapping_mul(2)));
        let warp = (sine(v.wrapping_mul(2).wrapping_sub(t)) >> 2) as u32;
        move |x| {
            let u = (x as u32 * step_x) >> 16;
            let sum = vertical
                + sine(u.wrapping_mul(2).wrapping_add(t).wrapping_add(warp))
                + sine(u.wrapping_add(v).wrapping_sub(t.wrapping_mul(3)))
                + sine(
                    u.wrapping_mul(3)
                        .wrapping_sub(v.wrapping_mul(2))
                        .wrapping_add(t),
                );
            // `sum` is within -508..=508.
            let index = ((sum + 512) >> 2) as u32;
            PLASMA_PALETTE[(index.wrapping_add(t) & 255) as usize]
        }
    });
}

const fn hash(mut n: u32) -> u32 {
    n = (n ^ 61) ^ (n >> 16);
    n = n.wrapping_mul(9);
    n ^= n >> 4;
    n = n.wrapping_mul(0x27d4_eb2d);
    n ^ (n >> 15)
}

/// Stars in three layers, drawn far to near so closer stars cover distant ones.
fn starfield(frame: &mut Frame<'_>, t: u32) {
    let background = yuv(3, 4, 14);
    frame.paint(|_| move |_| background);

    let (width, height) = (frame.width as u32, frame.height as u32);
    let base = (width * height / 2048).clamp(8, 512);
    // (count, pixels per frame, size, colour)
    let layers = [
        (base, 1, 1, yuv(104, 112, 144)),
        (base / 2, 2, 2, yuv(184, 196, 228)),
        (base / 6, 5, 3, yuv(255, 250, 232)),
    ];
    // Larger frames get proportionally larger stars.
    let scale = (height / 480).max(1);
    for (layer, (count, speed, size, color)) in (0u32..).zip(layers) {
        for star in 0..count {
            let seed = hash((layer << 16) | star);
            let x = (seed % width + width - (t % width) * speed % width) % width;
            let y = hash(seed) % height;
            frame.square(x as usize, y as usize, (size * scale) as usize, color);
        }
    }
}

/// Sunset sky with a slotted sun above a perspective grid moving toward the viewer.
fn retro_bars(frame: &mut Frame<'_>, t: u32) {
    let (width, height) = (frame.width as i32, frame.height as i32);
    let horizon = height * 9 / 16;
    let sun_radius = (height * 5 / 16).min(width * 3 / 8);
    let sun_center = horizon - sun_radius / 2;
    let slot = (height / 24).max(4);
    let slot_shift = (t % slot as u32) as i32;
    let line = (height / 240).max(1);
    let grid = yuv(255, 48, 196);
    // Grid column spacing: pixels at the bottom edge, in 24.8 fixed point.
    let cell = (height / 4).max(8) << 8;

    frame.paint(|row| {
        let y = row as i32;
        let above = y < horizon;
        let mut backdrop = yuv(255, 214, 244);
        let mut sun = None;
        let mut sun_half = -1;
        // 8.8 world units per pixel on this ground row.
        let mut world_step = 0;
        if above {
            let depth = y * 256 / horizon.max(1);
            backdrop = rgb(if depth < 160 {
                mix([8, 6, 36], [72, 16, 96], depth * 256 / 160)
            } else {
                mix([72, 16, 96], [220, 56, 128], (depth - 160) * 256 / 96)
            });
            let dy = y - sun_center;
            sun_half = (sun_radius * sun_radius - dy * dy)
                .checked_isqrt()
                .unwrap_or(-1);
            // Slots widen toward the horizon and scroll downward.
            let gap = (dy.max(0) * slot / sun_radius.max(1)).min(slot - 1);
            if dy < 0 || (dy - slot_shift).rem_euclid(slot) >= gap {
                let along = ((dy + sun_radius) * 128 / sun_radius.max(1)).clamp(0, 256);
                sun = Some(rgb(mix([255, 232, 80], [255, 40, 144], along)));
            }
        } else if y >= horizon + line {
            let dy = y - horizon;
            let ground = height - horizon;
            // Depth is inversely proportional to screen distance from the horizon.
            let scroll = (t % 64) as i32 * 16;
            let depth = ground * 1024 / dy + scroll;
            let next = ground * 1024 / (dy + line) + scroll;
            // Rows and columns closer than a few pixels would merge into a solid
            // band, so the grid gives way to a haze near the horizon.
            backdrop = if depth - next < 256 && depth >> 10 != next >> 10 {
                grid
            } else {
                let floor = mix([40, 6, 56], [10, 4, 24], dy * 256 / ground);
                let haze = (dy * 1024 / ground).min(256);
                rgb(mix([168, 28, 140], floor, haze))
            };
            let step = (ground << 8) / dy;
            if step * line * 6 <= cell {
                world_step = step;
            }
        }
        move |x| {
            let x = x as i32 - width / 2;
            if above {
                match sun {
                    Some(color) if x.abs() <= sun_half => color,
                    _ => backdrop,
                }
            } else if world_step > 0 {
                // A vertical line lies where the next `line` pixels cross a cell.
                let world = x * world_step;
                if world.div_euclid(cell) != (world + line * world_step).div_euclid(cell) {
                    grid
                } else {
                    backdrop
                }
            } else {
                backdrop
            }
        }
    });
}
