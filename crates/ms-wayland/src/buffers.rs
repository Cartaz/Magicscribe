//! Reusable shm buffers that only repaint what changed since each one was last shown.

use ms_render::PxRect;
use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use tracing::warn;
use wayland_client::protocol::{wl_shm, wl_surface::WlSurface};

/// More than this only helps compositors that hold on to several frames at once.
const MAX_BUFFERS: usize = 3;

struct RingBuffer {
    buffer: Buffer,
    /// Area changed on screen since this buffer was painted.
    stale: Option<PxRect>,
}

pub struct BufferRing {
    pool: SlotPool,
    buffers: Vec<RingBuffer>,
    width: u32,
    height: u32,
}

impl BufferRing {
    pub fn new(shm: &Shm, width: u32, height: u32) -> Option<Self> {
        let bytes = width as usize * height as usize * 4;
        let pool = SlotPool::new(bytes, shm)
            .inspect_err(|err| warn!("Buffer {width}x{height} non allocabile: {err}"))
            .ok()?;
        Some(Self {
            pool,
            buffers: Vec::new(),
            width,
            height,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Attaches a buffer showing the current content, of which `damage` changed since the last
    /// call. `paint(pixels, rect)` must repaint at least `rect`.
    ///
    /// Returns `false`, without painting, while the compositor is still using every buffer.
    pub fn present(
        &mut self,
        surface: &WlSurface,
        damage: PxRect,
        paint: impl FnOnce(&mut [u8], PxRect),
    ) -> bool {
        let Some(index) = self.free_buffer() else {
            return false;
        };
        let mut rect = damage;
        if let Some(stale) = self.buffers[index].stale {
            rect = rect.union(stale);
        }
        let Some(pixels) = self.buffers[index].buffer.canvas(&mut self.pool) else {
            return false;
        };
        paint(pixels, rect);

        for (i, other) in self.buffers.iter_mut().enumerate() {
            if i == index {
                other.stale = None;
            } else {
                damage.add_to(&mut other.stale);
            }
        }
        if let Err(err) = self.buffers[index].buffer.attach_to(surface) {
            warn!("Buffer non utilizzabile: {err}");
            return false;
        }
        surface.damage_buffer(
            damage.x as i32,
            damage.y as i32,
            damage.w as i32,
            damage.h as i32,
        );
        true
    }

    fn free_buffer(&mut self) -> Option<usize> {
        for (i, entry) in self.buffers.iter().enumerate() {
            if entry.buffer.canvas(&mut self.pool).is_some() {
                return Some(i);
            }
        }
        if self.buffers.len() >= MAX_BUFFERS {
            return None;
        }
        let (buffer, _) = self
            .pool
            .create_buffer(
                self.width as i32,
                self.height as i32,
                (self.width * 4) as i32,
                wl_shm::Format::Argb8888,
            )
            .inspect_err(|err| warn!("Buffer non allocabile: {err}"))
            .ok()?;
        self.buffers.push(RingBuffer {
            buffer,
            stale: Some(PxRect::full(self.width, self.height)),
        });
        Some(self.buffers.len() - 1)
    }
}
