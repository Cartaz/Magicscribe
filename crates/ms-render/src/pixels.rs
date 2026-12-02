//! Physical pixel rectangles and `wl_shm` pixel format conversion.

use tiny_skia::Pixmap;

/// Rectangle in physical buffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl PxRect {
    pub const fn full(w: u32, h: u32) -> Self {
        Self { x: 0, y: 0, w, h }
    }

    /// Smallest rectangle covering the given edges, clipped to a `w × h` buffer.
    pub fn clipped(x0: f64, y0: f64, x1: f64, y1: f64, w: u32, h: u32) -> Option<Self> {
        let x0 = x0.floor().clamp(0.0, f64::from(w)) as u32;
        let y0 = y0.floor().clamp(0.0, f64::from(h)) as u32;
        let x1 = x1.ceil().clamp(0.0, f64::from(w)) as u32;
        let y1 = y1.ceil().clamp(0.0, f64::from(h)) as u32;
        (x1 > x0 && y1 > y0).then(|| Self {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    pub fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }

    /// Adds this rectangle to an accumulated damage area.
    pub fn add_to(self, damage: &mut Option<Self>) {
        *damage = Some(damage.map_or(self, |d| d.union(self)));
    }

    /// Byte range of row `row` (relative to this rectangle) in a 4-byte-per-pixel buffer.
    pub fn row_bytes(&self, row: u32, buffer_width: u32) -> std::ops::Range<usize> {
        let start = ((self.y + row) as usize * buffer_width as usize + self.x as usize) * 4;
        start..start + self.w as usize * 4
    }
}

/// Converts premultiplied RGBA (`tiny-skia`) into `wl_shm::Format::Argb8888`
/// (premultiplied `[B, G, R, A]` on little-endian architectures).
pub fn copy_rgba_to_argb8888(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len());
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        *d = [s[2], s[1], s[0], s[3]];
    }
}

/// Converts `rect` of a full-size RGBA image into the same place of an ARGB8888 buffer.
pub fn copy_rect_to_argb8888(src: &[u8], dst: &mut [u8], rect: PxRect, buffer_width: u32) {
    for row in 0..rect.h {
        let range = rect.row_bytes(row, buffer_width);
        copy_rgba_to_argb8888(&src[range.clone()], &mut dst[range]);
    }
}

/// Writes a `rect`-sized RGBA `tile` at `rect` of an ARGB8888 buffer.
pub fn copy_tile_to_argb8888(tile: &Pixmap, dst: &mut [u8], rect: PxRect, buffer_width: u32) {
    for row in 0..rect.h {
        let src = PxRect::full(rect.w, rect.h).row_bytes(row, rect.w);
        copy_rgba_to_argb8888(
            &tile.data()[src],
            &mut dst[rect.row_bytes(row, buffer_width)],
        );
    }
}

/// Copy of the `rect` area of `layer`.
pub fn extract_tile(layer: &Pixmap, rect: PxRect) -> Option<Pixmap> {
    let mut tile = Pixmap::new(rect.w, rect.h)?;
    for row in 0..rect.h {
        let dst = PxRect::full(rect.w, rect.h).row_bytes(row, rect.w);
        tile.data_mut()[dst].copy_from_slice(&layer.data()[rect.row_bytes(row, layer.width())]);
    }
    Some(tile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_rects_cover_partial_pixels_and_drop_offscreen_areas() {
        assert_eq!(
            PxRect::clipped(1.2, -5.0, 3.1, 2.0, 10, 10),
            Some(PxRect {
                x: 1,
                y: 0,
                w: 3,
                h: 2
            })
        );
        assert_eq!(PxRect::clipped(20.0, 0.0, 30.0, 5.0, 10, 10), None);
    }

    #[test]
    fn damage_accumulates_into_one_covering_rect() {
        let mut damage = None;
        PxRect {
            x: 5,
            y: 5,
            w: 2,
            h: 2,
        }
        .add_to(&mut damage);
        PxRect {
            x: 1,
            y: 6,
            w: 1,
            h: 4,
        }
        .add_to(&mut damage);
        assert_eq!(
            damage,
            Some(PxRect {
                x: 1,
                y: 5,
                w: 6,
                h: 5
            })
        );
    }

    #[test]
    fn only_the_requested_rect_is_converted() {
        let src: Vec<u8> = (0..4 * 4 * 2).collect();
        let mut dst = vec![0u8; src.len()];
        copy_rect_to_argb8888(
            &src,
            &mut dst,
            PxRect {
                x: 1,
                y: 1,
                w: 2,
                h: 1,
            },
            4,
        );
        assert_eq!(&dst[..20], &[0; 20]);
        assert_eq!(&dst[20..28], &[22, 21, 20, 23, 26, 25, 24, 27]);
        assert_eq!(&dst[28..], &[0; 4]);
    }
}
