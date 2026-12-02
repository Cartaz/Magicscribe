//! Helpers for Wayland fractional-scale, viewporter, and pixel format conversion.

use tiny_skia::Pixmap;

/// Converts premultiplied RGBA (`tiny-skia`) into Wayland `wl_shm::Format::Argb8888`
/// (premultiplied `[B, G, R, A]` on little-endian architectures).
#[inline]
pub fn copy_rgba_to_argb8888(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len());
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = s[2]; // B
        d[1] = s[1]; // G
        d[2] = s[0]; // R
        d[3] = s[3]; // A
    }
}

/// Convenience wrapper copying a `Pixmap` into a `wl_shm` slice.
#[inline]
pub fn write_pixmap_to_shm(pixmap: &Pixmap, dst: &mut [u8]) {
    copy_rgba_to_argb8888(pixmap.data(), dst);
}
