//! Layer-shell surfaces: one overlay per monitor plus the toolbar, palette and tooltip.

use ms_core::layout::Rect;
use ms_core::{Point, Stroke};
use ms_render::{
    CanvasLayer, ChromeRenderer, LogicalRect, PxRect, copy_rect_to_argb8888, copy_tile_to_argb8888,
    extract_tile,
};
use smithay_client_toolkit::{
    compositor::{CompositorState, FrameCallbackData, Region},
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface, LayerSurfaceConfigure,
        },
    },
    shm::Shm,
};
use std::rc::Rc;
use tiny_skia::{Pixmap, PixmapMut};
use wayland_client::{
    QueueHandle,
    globals::GlobalList,
    protocol::{wl_output::WlOutput, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::WpFractionalScaleV1,
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use crate::app::WaylandApp;
use crate::buffers::BufferRing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceRole {
    /// Drawing surface of the monitor with this id.
    Overlay(u32),
    Control,
    Floating,
    Tooltip,
}

/// Globals needed to create a surface.
pub struct SurfaceFactory {
    pub compositor: CompositorState,
    pub shm: Shm,
    layer_shell: LayerShell,
    fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
}

impl SurfaceFactory {
    pub fn bind(globals: &GlobalList, qh: &QueueHandle<WaylandApp>) -> Result<Self, String> {
        Ok(Self {
            compositor: CompositorState::bind(globals, qh)
                .map_err(|err| format!("wl_compositor: {err}"))?,
            shm: Shm::bind(globals, qh).map_err(|err| format!("wl_shm: {err}"))?,
            layer_shell: LayerShell::bind(globals, qh)
                .map_err(|err| format!("zwlr_layer_shell_v1: {err}"))?,
            fractional_scale_manager: globals.bind(qh, 1..=1, ()).ok(),
            viewporter: globals.bind(qh, 1..=1, ()).ok(),
        })
    }

    fn create(
        &self,
        qh: &QueueHandle<WaylandApp>,
        role: SurfaceRole,
        namespace: &str,
        output: &WlOutput,
        scale: f64,
    ) -> ShellSurface {
        let surface = self.compositor.create_surface(qh);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|manager| manager.get_viewport(&surface, qh, ()));
        let fractional_scale = self
            .fractional_scale_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(&surface, qh, role));
        // Everything lives in the Overlay layer so that annotations also cover fullscreen
        // windows; the toolbar stays above them because it is mapped later.
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some(namespace),
            Some(output),
        );
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        ShellSurface {
            layer,
            viewport,
            fractional_scale,
            scale,
            configured: false,
            waiting_frame: false,
        }
    }

    /// Restricts where a surface accepts the pointer (nowhere for `None`).
    pub fn set_input_rect(&self, surface: &WlSurface, rect: Option<Rect>) {
        let Ok(region) = Region::new(&self.compositor) else {
            return;
        };
        if let Some(rect) = rect {
            region.add(
                rect.x.round() as i32,
                rect.y.round() as i32,
                rect.w.round().max(1.0) as i32,
                rect.h.round().max(1.0) as i32,
            );
        }
        surface.set_input_region(Some(region.wl_region()));
    }
}

/// A layer surface with its scaling objects and frame pacing.
pub struct ShellSurface {
    pub layer: LayerSurface,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    pub scale: f64,
    pub configured: bool,
    /// A frame callback is pending: new content has to wait for it.
    pub waiting_frame: bool,
}

impl ShellSurface {
    pub fn surface(&self) -> &WlSurface {
        self.layer.wl_surface()
    }

    pub fn has_fractional_scale(&self) -> bool {
        self.fractional_scale.is_some()
    }

    pub fn can_draw(&self) -> bool {
        self.configured && !self.waiting_frame
    }

    fn physical_size(&self, width: u32, height: u32) -> (u32, u32) {
        let px = |logical: u32| (f64::from(logical) * self.scale).round().max(1.0) as u32;
        (px(width), px(height))
    }

    fn set_logical_size(&self, width: u32, height: u32) {
        if let Some(viewport) = &self.viewport {
            self.surface().set_buffer_scale(1);
            viewport.set_destination(width as i32, height as i32);
        } else {
            self.surface()
                .set_buffer_scale(self.scale.round().max(1.0) as i32);
        }
    }

    pub fn set_position(&self, x: f64, y: f64) {
        self.layer
            .set_margin(y.round() as i32, 0, 0, x.round() as i32);
    }

    /// Commits and asks to be told when the compositor is ready for the next frame.
    pub fn commit_frame(&mut self, qh: &QueueHandle<WaylandApp>) {
        let surface = self.surface();
        surface.frame(qh, FrameCallbackData(surface.clone()));
        surface.commit();
        self.waiting_frame = true;
    }
}

impl Drop for ShellSurface {
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional_scale) = self.fractional_scale.take() {
            fractional_scale.destroy();
        }
    }
}

/// Ink to show on the overlays.
#[derive(Clone, Copy)]
pub struct Ink<'a> {
    pub visible: bool,
    pub strokes: &'a [Rc<Stroke>],
    pub live: Option<(&'a Stroke, LogicalRect)>,
}

/// Transparent drawing surface covering one monitor.
pub struct OverlayView {
    pub output_id: u32,
    pub output: WlOutput,
    pub output_name: Option<String>,
    pub shell: ShellSurface,
    pub canvas: CanvasLayer,
    /// Full-size buffers, held only while there is ink on this monitor.
    ring: Option<BufferRing>,
    /// 1×1 transparent buffer stretched over the monitor when there is no ink.
    blank: Option<BufferRing>,
    showing_blank: bool,
    pending: Option<PxRect>,
    needs_draw: bool,
}

impl OverlayView {
    pub fn new(
        factory: &SurfaceFactory,
        qh: &QueueHandle<WaylandApp>,
        output_id: u32,
        output: WlOutput,
        output_name: Option<String>,
        geometry: OutputGeometry,
        accepts_input: bool,
    ) -> Self {
        let shell = factory.create(
            qh,
            SurfaceRole::Overlay(output_id),
            "magicscribe-overlay",
            &output,
            geometry.scale,
        );
        shell
            .layer
            .set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        shell.layer.set_size(0, 0);
        if !accepts_input {
            factory.set_input_rect(shell.surface(), None);
        }
        shell.surface().commit();
        Self {
            output_id,
            output,
            output_name,
            shell,
            canvas: CanvasLayer::new(
                geometry.origin,
                f64::from(geometry.width),
                f64::from(geometry.height),
                geometry.scale,
            ),
            ring: None,
            blank: None,
            showing_blank: false,
            pending: None,
            needs_draw: false,
        }
    }

    /// Applies a new position, size or scale; returns whether anything changed.
    pub fn set_geometry(&mut self, origin: Point, width: u32, height: u32, scale: f64) -> bool {
        self.shell.scale = scale;
        let changed = self
            .canvas
            .set_geometry(origin, f64::from(width), f64::from(height), scale);
        if changed {
            self.ring = None;
            self.showing_blank = false;
        }
        changed
    }

    pub fn logical_size(&self) -> (u32, u32) {
        let (width, height) = self.canvas.logical_size();
        (width as u32, height as u32)
    }

    /// Schedules a redraw; `damage` is the area touched by the live stroke, if any.
    pub fn request(&mut self, damage: Option<LogicalRect>) {
        if let Some(damage) = damage {
            let Some(rect) = self.canvas.to_px(damage) else {
                return;
            };
            rect.add_to(&mut self.pending);
        }
        self.needs_draw = true;
    }

    /// Draws the scheduled changes, unless the compositor is not ready yet.
    pub fn draw(&mut self, factory: &SurfaceFactory, qh: &QueueHandle<WaylandApp>, ink: Ink<'_>) {
        if !self.needs_draw || !self.shell.can_draw() {
            return;
        }
        self.needs_draw = false;

        let live = ink
            .live
            .filter(|(_, bounds)| ink.visible && self.canvas.to_px(*bounds).is_some());
        if let Some(changed) = self.canvas.sync(ink.strokes) {
            changed.add_to(&mut self.pending);
        }
        if live.is_none() && !(ink.visible && self.canvas.holds_pixels()) {
            self.draw_blank(factory, qh);
            return;
        }

        let (width, height) = self.canvas.physical_size();
        if self.ring.as_ref().map(BufferRing::size) != Some((width, height)) {
            self.ring = BufferRing::new(&factory.shm, width, height);
            self.pending = Some(PxRect::full(width, height));
        }
        let (Some(ring), Some(damage)) = (self.ring.as_mut(), self.pending) else {
            return;
        };
        let canvas = &self.canvas;
        let shown = ring.present(self.shell.surface(), damage, |pixels, rect| {
            canvas.paint(live.map(|(stroke, _)| stroke), rect, pixels);
        });
        if shown {
            self.pending = None;
            self.showing_blank = false;
            self.set_logical_size();
        } else {
            self.needs_draw = true;
        }
        self.shell.commit_frame(qh);
    }

    fn draw_blank(&mut self, factory: &SurfaceFactory, qh: &QueueHandle<WaylandApp>) {
        self.ring = None;
        self.pending = None;
        if self.showing_blank {
            return;
        }
        // Without a viewport the buffer has to cover the monitor by itself.
        let (width, height) = if self.shell.viewport.is_some() {
            (1, 1)
        } else {
            self.canvas.physical_size()
        };
        if self.blank.as_ref().map(BufferRing::size) != Some((width, height)) {
            self.blank = BufferRing::new(&factory.shm, width, height);
        }
        let Some(blank) = self.blank.as_mut() else {
            return;
        };
        let full = PxRect::full(width, height);
        if blank.present(self.shell.surface(), full, |pixels, _| pixels.fill(0)) {
            self.showing_blank = true;
            self.set_logical_size();
        } else {
            self.needs_draw = true;
        }
        self.shell.commit_frame(qh);
    }

    fn set_logical_size(&self) {
        let (width, height) = self.logical_size();
        self.shell.set_logical_size(width, height);
    }
}

/// Initial placement of a [`ChromeSurface`].
pub struct ChromePlacement<'a> {
    pub output: &'a WlOutput,
    pub scale: f64,
    pub position: Point,
    pub size: (u32, u32),
    /// Area accepting the pointer.
    pub input: Option<Rect>,
    pub keyboard: KeyboardInteractivity,
}

/// Small surface whose artwork is cached, with an optional animated area on top.
pub struct ChromeSurface {
    pub shell: ShellSurface,
    width: u32,
    height: u32,
    ring: Option<BufferRing>,
    art: Option<Pixmap>,
    art_dirty: bool,
    animation_dirty: bool,
}

impl ChromeSurface {
    pub fn new(
        factory: &SurfaceFactory,
        qh: &QueueHandle<WaylandApp>,
        role: SurfaceRole,
        namespace: &str,
        placement: &ChromePlacement<'_>,
    ) -> Self {
        let shell = factory.create(qh, role, namespace, placement.output, placement.scale);
        let (width, height) = placement.size;
        shell.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        shell.layer.set_keyboard_interactivity(placement.keyboard);
        shell.layer.set_size(width, height);
        shell.set_position(placement.position.x, placement.position.y);
        factory.set_input_rect(shell.surface(), placement.input);
        shell.surface().commit();
        Self {
            shell,
            width,
            height,
            ring: None,
            art: None,
            art_dirty: true,
            animation_dirty: false,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Moves and resizes the surface; the redraw follows the compositor's configure.
    pub fn place(
        &mut self,
        factory: &SurfaceFactory,
        position: Point,
        size: (u32, u32),
        input: Option<Rect>,
    ) {
        self.shell.set_position(position.x, position.y);
        if size != (self.width, self.height) {
            self.shell.layer.set_size(size.0, size.1);
            factory.set_input_rect(self.shell.surface(), input);
        }
        self.shell.surface().commit();
    }

    pub fn configure(&mut self, configure: &LayerSurfaceConfigure) {
        if configure.new_size.0 > 0 {
            self.width = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.height = configure.new_size.1;
        }
        self.shell.configured = true;
        self.shell.waiting_frame = false;
        self.art_dirty = true;
    }

    pub fn set_scale(&mut self, scale: f64) -> bool {
        let changed = (self.shell.scale - scale).abs() > 1e-4;
        if changed {
            self.shell.scale = scale;
            self.art_dirty = true;
        }
        changed
    }

    /// The artwork changed.
    pub fn request(&mut self) {
        self.art_dirty = true;
    }

    /// Only the animated area changed.
    pub fn request_animation(&mut self) {
        self.animation_dirty = true;
    }

    /// Redraws if needed and if the compositor is ready. `paint_art` draws everything but the
    /// `animated` area, which `paint_animation` draws over a copy of the artwork.
    pub fn draw(
        &mut self,
        factory: &SurfaceFactory,
        qh: &QueueHandle<WaylandApp>,
        renderer: &mut ChromeRenderer,
        animated: Option<Rect>,
        paint_art: impl FnOnce(&mut ChromeRenderer, &mut PixmapMut<'_>, f32),
        paint_animation: impl FnOnce(&mut ChromeRenderer, &mut PixmapMut<'_>, PxRect, f32),
    ) {
        if !(self.art_dirty || self.animation_dirty) || !self.shell.can_draw() {
            return;
        }
        let scale = self.shell.scale;
        let (width, height) = self.shell.physical_size(self.width, self.height);
        if self.ring.as_ref().map(BufferRing::size) != Some((width, height)) {
            self.ring = BufferRing::new(&factory.shm, width, height);
            self.art = Pixmap::new(width, height);
            self.art_dirty = true;
        }
        let (Some(ring), Some(art)) = (self.ring.as_mut(), self.art.as_mut()) else {
            return;
        };
        let animated = animated.and_then(|rect| {
            PxRect::clipped(
                rect.x * scale,
                rect.y * scale,
                (rect.x + rect.w) * scale,
                (rect.y + rect.h) * scale,
                width,
                height,
            )
        });
        let damage = match (self.art_dirty, animated) {
            (true, _) => PxRect::full(width, height),
            (false, Some(rect)) => rect,
            (false, None) => {
                self.animation_dirty = false;
                return;
            }
        };
        if self.art_dirty {
            paint_art(renderer, &mut art.as_mut(), scale as f32);
        }
        let art = &*art;
        let shown = ring.present(self.shell.surface(), damage, |pixels, rect| {
            copy_rect_to_argb8888(art.data(), pixels, rect, width);
            if let Some(area) = animated
                && let Some(mut tile) = extract_tile(art, area)
            {
                paint_animation(renderer, &mut tile.as_mut(), area, scale as f32);
                copy_tile_to_argb8888(&tile, pixels, area, width);
            }
        });
        if shown {
            self.art_dirty = false;
            self.animation_dirty = false;
            self.shell.set_logical_size(self.width, self.height);
        }
        self.shell.commit_frame(qh);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OutputGeometry {
    pub origin: Point,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
}
