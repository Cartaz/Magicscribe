//! Redraw scheduling for every surface.

use ms_core::ControlPanelLayout;
use ms_core::layout::Rect;
use ms_render::{
    ChromeRenderer, ControlRenderState, FLOATING_DOT_CENTER, LiveStroke, LogicalRect,
    copy_rgba_to_argb8888, create_eraser_cursor,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use wayland_client::protocol::wl_shm;

use crate::app::WaylandApp;
use crate::surfaces::Ink;

impl WaylandApp {
    // --- Overlays ---

    /// The committed strokes or their visibility changed.
    pub(crate) fn refresh_overlays(&mut self) {
        for overlay in &mut self.overlays {
            overlay.request(None);
        }
        self.draw_overlays();
    }

    /// The stroke being drawn changed inside `dirty`.
    pub(crate) fn refresh_live(&mut self, dirty: LogicalRect) {
        for overlay in &mut self.overlays {
            overlay.request(Some(dirty));
        }
        self.draw_overlays();
    }

    pub(crate) fn draw_overlays(&mut self) {
        let ink = Ink {
            visible: self.controller.is_visible(),
            strokes: self.controller.strokes(),
            live: self
                .live
                .as_ref()
                .map(|live: &LiveStroke| (live.stroke(), live.bounds())),
        };
        for overlay in &mut self.overlays {
            overlay.draw(&self.factory, &self.qh, ink);
        }
        let broken: Vec<u32> = self
            .overlays
            .iter()
            .filter(|overlay| overlay.is_broken())
            .map(|overlay| overlay.output_id)
            .collect();
        if !broken.is_empty() {
            // Out of the list first: closing one ends the stroke, which draws the overlays again.
            self.overlays.retain(|overlay| !overlay.is_broken());
            for output_id in broken {
                self.overlay_closed(output_id);
            }
        }
        self.schedule_acquire_retry();
        self.schedule_gpu_release();
    }

    // --- Toolbar, floating palette and tooltip ---

    pub(crate) fn refresh_control(&mut self) {
        if let Some(control) = &mut self.control {
            control.request();
        }
        self.draw_control();
        self.refresh_tooltip();
    }

    pub(crate) fn refresh_floating(&mut self) {
        if let Some(floating) = &mut self.floating {
            floating.request();
        }
        self.draw_floating();
    }

    pub(crate) fn animate_chrome(&mut self) {
        if let Some(control) = &mut self.control {
            control.request_animation();
        }
        if let Some(floating) = &mut self.floating {
            floating.request_animation();
        }
        self.draw_control();
        self.draw_floating();
    }

    pub(crate) fn draw_control(&mut self) {
        let layout = self.control_layout();
        let pulse = self.pulse_alpha();
        let config = self.controller.current_config();
        let state = ControlRenderState {
            annotations_visible: self.controller.is_visible(),
            can_undo: self.controller.can_undo(),
            can_redo: self.controller.can_redo(),
            current_tool: config.tool_type,
            current_color: &config.color,
            current_size: self.slider_preview.map_or(config.size, f64::from),
            color_available: config.tool_type.spec().supports_color(),
            hovered: self.control_hovered,
            pressed: self.control_pressed,
        };
        let Some(control) = &mut self.control else {
            return;
        };
        let center = layout.drawing_toggle_rect.center();
        control.draw(
            &self.factory,
            &self.qh,
            &mut self.chrome_renderer,
            visible_dot_area(&layout),
            |renderer, target, scale| {
                renderer.render_control_panel(target, &layout, &state, scale);
            },
            |renderer, tile, rect, scale| {
                renderer.draw_status_dot(tile, rect, center, pulse, scale);
            },
        );
    }

    pub(crate) fn draw_floating(&mut self) {
        let pulse = self.pulse_alpha();
        let Some(floating) = &mut self.floating else {
            return;
        };
        floating.draw(
            &self.factory,
            &self.qh,
            &mut self.chrome_renderer,
            Some(ChromeRenderer::status_dot_bounds(FLOATING_DOT_CENTER)),
            |renderer, target, scale| {
                renderer.render_floating_palette(target, pulse.is_some(), scale);
            },
            |renderer, tile, rect, scale| {
                renderer.draw_status_dot(tile, rect, FLOATING_DOT_CENTER, pulse, scale);
            },
        );
    }

    pub(crate) fn draw_tooltip(&mut self) {
        let Some(tooltip) = &mut self.tooltip else {
            return;
        };
        let width = f64::from(tooltip.surface.size().0);
        let text = &tooltip.text;
        tooltip.surface.draw(
            &self.factory,
            &self.qh,
            &mut self.chrome_renderer,
            None,
            |renderer, target, scale| renderer.render_tooltip(target, text, width, scale),
            |_, _, _, _| {},
        );
    }

    // --- Eraser cursor ---

    pub(crate) fn set_eraser_cursor(&mut self, serial: u32, diameter: f64, scale: u32) {
        let Some(pointer) = &self.pointer else {
            return;
        };
        let image = create_eraser_cursor(diameter, f64::from(scale));
        let (width, height) = (image.pixmap.width(), image.pixmap.height());
        let pool = match &mut self.cursor_pool {
            Some(pool) => pool,
            slot => match SlotPool::new(16384, &self.factory.shm) {
                Ok(pool) => slot.insert(pool),
                Err(_) => return,
            },
        };
        let Ok((buffer, pixels)) = pool.create_buffer(
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Argb8888,
        ) else {
            return;
        };
        // The pool rounds slots up: the buffer may be longer than the image.
        let image_bytes = image.pixmap.data();
        copy_rgba_to_argb8888(image_bytes, &mut pixels[..image_bytes.len()]);
        let surface = &self.cursor_surface;
        surface.set_buffer_scale(image.buffer_scale as i32);
        let _ = buffer.attach_to(surface);
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.commit();
        pointer.set_cursor(serial, Some(surface), image.hotspot_x, image.hotspot_y);
    }
}

/// Part of the toolbar's status dot that is not scrolled out of view.
fn visible_dot_area(layout: &ControlPanelLayout) -> Option<Rect> {
    let dot = ChromeRenderer::status_dot_bounds(layout.drawing_toggle_rect.center());
    if layout.max_scroll <= 0.0 {
        return Some(dot);
    }
    let view = layout.viewport_rect;
    let top = dot.y.max(view.y);
    let bottom = (dot.y + dot.h).min(view.y + view.h);
    (bottom > top).then(|| Rect::new(dot.x, top, dot.w, bottom - top))
}
