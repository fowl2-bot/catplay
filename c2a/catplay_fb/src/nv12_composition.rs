//! Allocation-free, CPU-mapped linear NV12 copies. No scaling or color conversion.
//! Callers own DMA-BUF synchronization, surface lifetimes and color compatibility.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Layout {
    pub width: usize,
    pub height: usize,
    pub y_stride: usize,
    pub uv_stride: usize,
    /// Offset of interleaved U,V from the start of the mapping.
    /// May include coded-height padding or an alignment gap.
    pub uv_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nv12ComposeError {
    Layout,
    Buffer,
    Region,
    Overlap,
    RegionCount,
}

impl Nv12Layout {
    /// Full stride rows must be mapped, including padding. Luma begins at offset 0.
    fn validate(self, len: usize) -> Result<(), Nv12ComposeError> {
        if self.width == 0
            || self.height == 0
            || self.width % 2 != 0
            || self.height % 2 != 0
            || self.y_stride < self.width
            || self.uv_stride < self.width
            || self.uv_stride % 2 != 0
            || self.uv_offset % 2 != 0
        {
            return Err(Nv12ComposeError::Layout);
        }
        let y_end = self
            .y_stride
            .checked_mul(self.height)
            .ok_or(Nv12ComposeError::Layout)?;
        if self.uv_offset < y_end {
            return Err(Nv12ComposeError::Layout);
        }
        let end = self
            .uv_stride
            .checked_mul(self.height / 2)
            .and_then(|n| self.uv_offset.checked_add(n))
            .ok_or(Nv12ComposeError::Layout)?;
        if end > len {
            return Err(Nv12ComposeError::Buffer);
        }
        Ok(())
    }

    fn validate_region(self, r: Nv12Rect) -> Result<(), Nv12ComposeError> {
        if r.width == 0
            || r.height == 0
            || (r.x | r.y | r.width | r.height) % 2 != 0
            || r.x.checked_add(r.width).is_none_or(|x| x > self.width)
            || r.y.checked_add(r.height).is_none_or(|y| y > self.height)
        {
            return Err(Nv12ComposeError::Region);
        }
        Ok(())
    }
}

/// One borrowed source and a same-size destination region.
pub struct Nv12Blit<'a> {
    pub source: &'a [u8],
    pub layout: Nv12Layout,
    pub source_rect: Nv12Rect,
    pub dest_x: usize,
    pub dest_y: usize,
}

impl Nv12Blit<'_> {
    fn dest_rect(&self) -> Nv12Rect {
        Nv12Rect {
            x: self.dest_x,
            y: self.dest_y,
            width: self.source_rect.width,
            height: self.source_rect.height,
        }
    }
}

fn overlaps(a: Nv12Rect, b: Nv12Rect) -> bool {
    // All rectangles have passed checked validation before this is called.
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Copy one or two non-overlapping, chroma-aligned regions into a caller-owned
/// linear NV12 mapping. Invalid input leaves the entire destination unchanged.
/// Uncovered pixels, gaps and row padding are untouched, so the caller must
/// initialize any uncovered content. Sources must have compatible matrix/range.
/// DMA mappings must be CPU-readable/writable respectively, with no aliasing
/// of underlying storage (including distinct mappings of the same DMA-BUF);
/// release them only after all consumers and references have finished.
pub fn compose_nv12(destination: &mut [u8], layout: Nv12Layout, blits: &[Nv12Blit<'_>]) -> Result<(), Nv12ComposeError> {
    if !(1..=2).contains(&blits.len()) {
        return Err(Nv12ComposeError::RegionCount);
    }
    layout.validate(destination.len())?;
    for blit in blits {
        blit.layout.validate(blit.source.len())?;
        blit.layout.validate_region(blit.source_rect)?;
        layout.validate_region(blit.dest_rect())?;
    }
    if blits.len() == 2 && overlaps(blits[0].dest_rect(), blits[1].dest_rect()) {
        return Err(Nv12ComposeError::Overlap);
    }
    for blit in blits {
        let src = blit.source_rect;
        let dst = blit.dest_rect();
        for row in 0..src.height {
            let s = (src.y + row) * blit.layout.y_stride + src.x;
            let d = (dst.y + row) * layout.y_stride + dst.x;
            destination[d..d + src.width].copy_from_slice(&blit.source[s..s + src.width]);
        }
        for row in 0..src.height / 2 {
            let s = blit.layout.uv_offset + (src.y / 2 + row) * blit.layout.uv_stride + src.x;
            let d = layout.uv_offset + (dst.y / 2 + row) * layout.uv_stride + dst.x;
            destination[d..d + src.width].copy_from_slice(&blit.source[s..s + src.width]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(w: usize, h: usize, ys: usize, uvs: usize, offset: usize) -> Nv12Layout {
        Nv12Layout {
            width: w,
            height: h,
            y_stride: ys,
            uv_stride: uvs,
            uv_offset: offset,
        }
    }

    fn blit(source: &[u8], layout: Nv12Layout, rect: Nv12Rect, x: usize, y: usize) -> Nv12Blit<'_> {
        Nv12Blit {
            source,
            layout,
            source_rect: rect,
            dest_x: x,
            dest_y: y,
        }
    }

    fn rect(x: usize, y: usize, width: usize, height: usize) -> Nv12Rect {
        Nv12Rect { x, y, width, height }
    }

    #[test]
    fn side_by_side_preserves_chroma_and_padding() {
        let sl = layout(2, 4, 4, 6, 20);
        let dl = layout(4, 4, 8, 10, 40);
        let mut left = [0xee; 32];
        let mut right = [0xee; 32];
        for row in 0..4 {
            left[row * 4..row * 4 + 2].fill(32 + row as u8);
            right[row * 4..row * 4 + 2].fill(200 + row as u8);
        }
        for row in 0..2 {
            left[20 + row * 6..22 + row * 6].copy_from_slice(&[70, 190]);
            right[20 + row * 6..22 + row * 6].copy_from_slice(&[180, 60]);
        }
        let mut output = [0xaa; 64];
        compose_nv12(
            &mut output,
            dl,
            &[blit(&left, sl, rect(0, 0, 2, 4), 0, 0), blit(&right, sl, rect(0, 0, 2, 4), 2, 0)],
        )
        .unwrap();
        for row in 0..4 {
            assert_eq!(
                &output[row * 8..row * 8 + 8],
                &[
                    32 + row as u8,
                    32 + row as u8,
                    200 + row as u8,
                    200 + row as u8,
                    0xaa,
                    0xaa,
                    0xaa,
                    0xaa
                ]
            );
        }
        for row in 0..2 {
            assert_eq!(
                &output[40 + row * 10..50 + row * 10],
                &[70, 190, 180, 60, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa]
            );
        }
        assert_eq!(&output[32..40], &[0xaa; 8]);
        assert_eq!(&output[60..64], &[0xaa; 4]);
    }

    #[test]
    fn crop_and_stack_use_correct_chroma_rows() {
        let sl = layout(4, 4, 4, 4, 16);
        let source = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 70, 180, 80, 170, 90, 160, 100, 150,
        ];
        let mut out = [0xff; 24];
        compose_nv12(
            &mut out,
            sl,
            &[blit(&source, sl, rect(2, 2, 2, 2), 0, 0), blit(&source, sl, rect(0, 0, 2, 2), 0, 2)],
        )
        .unwrap();
        assert_eq!(
            out,
            [
                10, 11, 255, 255, 14, 15, 255, 255, 0, 1, 255, 255, 4, 5, 255, 255, 100, 150, 255, 255, 70, 180, 255, 255
            ]
        );
    }

    #[test]
    fn invalid_second_source_is_transactional() {
        let l = layout(4, 4, 4, 4, 16);
        let source = [17; 24];
        let mut out = [0xaa; 24];
        let first = blit(&source, l, rect(0, 0, 2, 4), 0, 0);
        let second = blit(&source[..23], l, rect(0, 0, 2, 4), 2, 0);
        assert_eq!(compose_nv12(&mut out, l, &[first, second]), Err(Nv12ComposeError::Buffer));
        assert_eq!(out, [0xaa; 24]);
    }

    #[test]
    fn rejects_overlap_and_odd_or_overflowing_regions() {
        let l = layout(4, 4, 4, 4, 16);
        let src = [42; 24];
        let mut out = [0xaa; 24];
        assert_eq!(
            compose_nv12(
                &mut out,
                l,
                &[blit(&src, l, rect(0, 0, 2, 4), 0, 0), blit(&src, l, rect(0, 0, 2, 2), 0, 2)]
            ),
            Err(Nv12ComposeError::Overlap)
        );
        for r in [
            rect(1, 0, 2, 2),
            rect(0, 1, 2, 2),
            rect(0, 0, 1, 2),
            rect(0, 0, 2, 3),
            rect(0, 0, 0, 2),
            rect(usize::MAX - 1, 0, 4, 2),
            rect(2, 2, 4, 2),
        ] {
            assert_eq!(compose_nv12(&mut out, l, &[blit(&src, l, r, 0, 0)]), Err(Nv12ComposeError::Region));
        }
        assert_eq!(
            compose_nv12(&mut out, l, &[blit(&src, l, rect(0, 0, 2, 2), 2, 4)]),
            Err(Nv12ComposeError::Region)
        );
        assert_eq!(out, [0xaa; 24]);
    }

    #[test]
    fn rejects_invalid_mapping_and_count() {
        let l = layout(4, 4, 4, 4, 16);
        let src = [42; 24];
        let mut out = [0xaa; 24];
        for bad in [
            layout(4, 4, 4, 4, 14),
            layout(4, 4, 2, 4, 16),
            layout(4, 4, 4, 3, 16),
            layout(4, 4, usize::MAX, 4, 16),
            layout(4, 4, 4, 4, usize::MAX - 1),
            layout(3, 4, 4, 4, 16),
        ] {
            assert_eq!(
                compose_nv12(&mut out, bad, &[blit(&src, l, rect(0, 0, 2, 2), 0, 0)]),
                Err(Nv12ComposeError::Layout)
            );
        }
        assert_eq!(
            compose_nv12(&mut out[..23], l, &[blit(&src, l, rect(0, 0, 2, 2), 0, 0)]),
            Err(Nv12ComposeError::Buffer)
        );
        assert_eq!(compose_nv12(&mut out, l, &[]), Err(Nv12ComposeError::RegionCount));
        assert_eq!(out, [0xaa; 24]);
    }
}
