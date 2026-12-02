//! Pointer and keyboard interaction.

use ms_core::{ControlHitTarget, ControlPanelLayout, HotkeyDefaults, Point, ToolType};
use ms_render::LiveStroke;
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym};
use smithay_client_toolkit::seat::pointer::{BTN_LEFT, PointerEvent, PointerEventKind};
use wayland_client::protocol::wl_surface;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape as CursorShape;

use crate::app::WaylandApp;
use crate::surfaces::SurfaceRole;

const DRAG_THRESHOLD_PX: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CursorKey {
    Shape(CursorShape),
    Eraser { diameter: f64, scale: u32 },
}

/// Press on the toolbar logo or on the floating palette that may turn into a move.
///
/// Positions are reported relative to the surface, which takes a frame to move: in the meantime
/// they may refer to either place, and the one closest to where the pointer was heading is used.
#[derive(Debug, Clone, Copy)]
pub struct ShellDrag {
    /// Where the surface was grabbed, relative to it.
    grip: Point,
    moving: bool,
    /// Pointer position and last movement, in monitor coordinates.
    pointer: Point,
    velocity: Point,
    /// Place the surface may still have to leave.
    previous_origin: Option<Point>,
}

impl ShellDrag {
    fn new(origin: Point, (x, y): (f64, f64)) -> Self {
        Self {
            grip: Point::new(x, y),
            moving: false,
            pointer: Point::new(origin.x + x, origin.y + y),
            velocity: Point::new(0.0, 0.0),
            previous_origin: None,
        }
    }

    fn track(&mut self, origin: Point, (x, y): (f64, f64)) {
        let expected = Point::new(
            self.pointer.x + self.velocity.x,
            self.pointer.y + self.velocity.y,
        );
        let error = |p: &Point| (p.x - expected.x).hypot(p.y - expected.y);
        let pointer = self
            .previous_origin
            .into_iter()
            .chain([origin])
            .map(|origin| Point::new(origin.x + x, origin.y + y))
            .min_by(|a, b| error(a).total_cmp(&error(b)))
            .expect("at least one origin");
        self.velocity = Point::new(pointer.x - self.pointer.x, pointer.y - self.pointer.y);
        self.pointer = pointer;
    }

    /// Where the surface has to be for the grip to stay under the pointer.
    fn target(&self) -> Point {
        Point::new(
            (self.pointer.x - self.grip.x).round(),
            (self.pointer.y - self.grip.y).round(),
        )
    }
}

impl WaylandApp {
    pub(crate) fn surface_role(&self, surface: &wl_surface::WlSurface) -> Option<SurfaceRole> {
        let is = |chrome: Option<&crate::surfaces::ChromeSurface>| {
            chrome.is_some_and(|chrome| chrome.shell.surface() == surface)
        };
        if is(self.control.as_ref()) {
            return Some(SurfaceRole::Control);
        }
        if is(self.floating.as_ref()) {
            return Some(SurfaceRole::Floating);
        }
        if is(self.tooltip.as_ref().map(|tooltip| &tooltip.surface)) {
            return Some(SurfaceRole::Tooltip);
        }
        self.overlays
            .iter()
            .find(|overlay| overlay.shell.surface() == surface)
            .map(|overlay| SurfaceRole::Overlay(overlay.output_id))
    }

    pub(crate) fn sync_cursor(&mut self) {
        let (Some(serial), Some(surface)) = (
            self.last_pointer_enter_serial,
            self.pointer_surface.as_ref(),
        ) else {
            return;
        };
        let key = match self.surface_role(surface) {
            Some(SurfaceRole::Overlay(id)) => {
                if !self.controller.is_drawing_active() {
                    CursorKey::Shape(CursorShape::Default)
                } else if self.controller.current_tool() == ToolType::Eraser {
                    let scale = self
                        .overlays
                        .iter()
                        .find(|overlay| overlay.output_id == id)
                        .map_or(1.0, |overlay| overlay.shell.scale);
                    CursorKey::Eraser {
                        diameter: self.controller.current_config().size,
                        scale: scale.ceil().max(1.0) as u32,
                    }
                } else {
                    CursorKey::Shape(CursorShape::Crosshair)
                }
            }
            Some(SurfaceRole::Floating) => CursorKey::Shape(CursorShape::Pointer),
            Some(SurfaceRole::Control) => match self.control_hovered {
                Some(ControlHitTarget::SurfaceBackground) | None => {
                    CursorKey::Shape(CursorShape::Default)
                }
                Some(_) => CursorKey::Shape(CursorShape::Pointer),
            },
            Some(SurfaceRole::Tooltip) | None => return,
        };
        if self.last_cursor_key == Some(key) {
            return;
        }
        self.last_cursor_key = Some(key);
        match key {
            CursorKey::Shape(shape) => {
                if let Some(device) = &self.cursor_shape_device {
                    device.set_shape(serial, shape);
                }
            }
            CursorKey::Eraser { diameter, scale } => {
                self.set_eraser_cursor(serial, diameter, scale);
            }
        }
    }

    /// The pointer is gone: no release event will end what it was doing.
    pub(crate) fn pointer_lost(&mut self) {
        self.pointer_surface = None;
        self.last_pointer_enter_serial = None;
        self.last_cursor_key = None;
        self.interrupt_stroke();
        self.reset_control_interaction();
    }

    pub(crate) fn handle_pointer(&mut self, event: &PointerEvent) {
        match event.kind {
            PointerEventKind::Enter { serial } => {
                self.last_pointer_enter_serial = Some(serial);
                self.pointer_surface = Some(event.surface.clone());
                self.last_cursor_key = None;
            }
            PointerEventKind::Leave { .. }
                if self.pointer_surface.as_ref() == Some(&event.surface) =>
            {
                // While a button is held the pointer stays with its surface, unless the
                // compositor takes it away (lock screen, effects) along with the release.
                self.pointer_surface = None;
                self.last_cursor_key = None;
                self.interrupt_stroke();
                self.slider_preview = None;
                self.drag = None;
            }
            _ => {}
        }

        match self.surface_role(&event.surface) {
            Some(SurfaceRole::Control) => self.handle_control_pointer(event),
            Some(SurfaceRole::Floating) => self.handle_floating_pointer(event),
            Some(SurfaceRole::Overlay(id)) => self.handle_overlay_pointer(id, event),
            Some(SurfaceRole::Tooltip) | None => {}
        }

        if matches!(event.kind, PointerEventKind::Enter { .. }) {
            self.sync_cursor();
        }
    }

    // --- Moving the toolbar and the floating palette ---

    fn chrome_origin(&self) -> Point {
        let geom = &self.shell_geom;
        if geom.control_visible {
            Point::new(geom.control_x, geom.control_y)
        } else {
            Point::new(geom.floating_x, geom.floating_y)
        }
    }

    fn start_drag(&mut self, position: (f64, f64)) {
        self.drag = Some(ShellDrag::new(self.chrome_origin(), position));
    }

    fn drag_motion(&mut self, position: (f64, f64)) {
        let origin = self.chrome_origin();
        let Some(drag) = &mut self.drag else {
            return;
        };
        drag.track(origin, position);
        let (dx, dy) = (position.0 - drag.grip.x, position.1 - drag.grip.y);
        if !drag.moving && dx.hypot(dy) >= DRAG_THRESHOLD_PX {
            drag.moving = true;
            self.dismiss_tooltip();
        }
        self.apply_drag(false);
    }

    /// Moves the dragged surface, at most once per frame unless it is the `last` move.
    pub(crate) fn apply_drag(&mut self, last: bool) {
        let origin = self.chrome_origin();
        let Some(drag) = self.drag.as_mut().filter(|drag| drag.moving) else {
            return;
        };
        let Some(chrome) = self.control.as_mut().or(self.floating.as_mut()) else {
            return;
        };
        if !(last || chrome.shell.can_draw()) {
            return;
        }
        let target = drag.target();
        let geom = &mut self.shell_geom;
        let moved = if geom.control_visible {
            geom.move_control_to(target.x, target.y);
            Point::new(geom.control_x, geom.control_y)
        } else {
            geom.move_floating_to(target.x, target.y);
            Point::new(geom.floating_x, geom.floating_y)
        };
        if moved != origin {
            drag.previous_origin = Some(origin);
            chrome.shell.set_position(moved.x, moved.y);
            // Pending artwork goes out with the same commit.
            self.draw_control();
            self.draw_floating();
            if let Some(chrome) = self.control.as_mut().or(self.floating.as_mut())
                && (last || chrome.shell.can_draw())
            {
                chrome.shell.commit_frame(&self.qh);
            }
        }
    }

    /// A frame with the moved surface was shown.
    pub(crate) fn drag_frame_done(&mut self) {
        if let Some(drag) = &mut self.drag {
            drag.previous_origin = None;
        }
        self.apply_drag(false);
    }

    /// Ends a press, returning whether it moved the surface (`None` without a press).
    fn end_drag(&mut self) -> Option<bool> {
        self.apply_drag(true);
        self.drag.take().map(|drag| drag.moving)
    }

    // --- Toolbar ---

    fn handle_control_pointer(&mut self, event: &PointerEvent) {
        let layout = self.control_layout();
        let (x, y) = event.position;
        match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if self.slider_preview.is_some() {
                    self.preview_slider(&layout, x);
                } else if self.drag.is_some() {
                    self.drag_motion(event.position);
                } else {
                    self.set_hovered(layout.hit_test(x, y));
                }
            }
            PointerEventKind::Leave { .. } => {
                self.control_pressed = None;
                self.set_hovered(None);
                self.refresh_control();
            }
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => {
                let target = layout.hit_test(x, y);
                self.control_pressed = target;
                match target {
                    Some(ControlHitTarget::Logo) => {
                        self.start_drag(event.position);
                    }
                    Some(ControlHitTarget::SizeSlider) => self.preview_slider(&layout, x),
                    _ => {}
                }
                self.refresh_control();
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => self.release_on_control(&layout, x, y),
            PointerEventKind::Axis { vertical, .. }
                if layout.max_scroll > 0.0 && vertical.absolute != 0.0 =>
            {
                self.shell_geom.scroll_offset =
                    (layout.scroll_offset + vertical.absolute).clamp(0.0, layout.max_scroll);
                self.dismiss_tooltip();
                if self.slider_preview.is_none() && self.drag.is_none() {
                    let target = self.control_layout().hit_test(x, y);
                    self.set_hovered(target);
                }
                self.refresh_control();
            }
            _ => {}
        }
    }

    fn preview_slider(&mut self, layout: &ControlPanelLayout, x: f64) {
        let value = Some(layout.slider_value_for_x(x));
        if self.slider_preview != value {
            self.slider_preview = value;
            self.refresh_control();
        }
    }

    fn release_on_control(&mut self, layout: &ControlPanelLayout, x: f64, y: f64) {
        let pressed = self.control_pressed.take();
        if let Some(size) = self.slider_preview.take() {
            self.set_tool_size(f64::from(size));
        } else if let Some(moved) = self.end_drag() {
            if moved {
                self.refresh_control();
            } else {
                self.minimize_to_floating();
                return;
            }
        } else if let Some(target) = pressed
            && layout.hit_test(x, y) == Some(target)
        {
            match target {
                ControlHitTarget::DrawingToggle => self.toggle_drawing(),
                ControlHitTarget::Tool(tool) => self.select_tool(tool),
                ControlHitTarget::VisibilityToggle => self.toggle_visibility(),
                ControlHitTarget::Undo => self.undo(),
                ControlHitTarget::Redo => self.redo(),
                ControlHitTarget::Clear => self.clear_screen(),
                ControlHitTarget::ColorSwatch(index) => {
                    if self.controller.current_tool().spec().supports_color()
                        && let Some(color) = ControlPanelLayout::color_preset(index)
                    {
                        self.select_color(color);
                    }
                }
                ControlHitTarget::Logo
                | ControlHitTarget::SizeSlider
                | ControlHitTarget::SurfaceBackground => {}
            }
        }
        self.set_hovered(layout.hit_test(x, y));
        self.refresh_control();
    }

    // --- Floating palette ---

    fn handle_floating_pointer(&mut self, event: &PointerEvent) {
        match event.kind {
            PointerEventKind::Motion { .. } => self.drag_motion(event.position),
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => self.start_drag(event.position),
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                let clicked = self.end_drag() == Some(false);
                if clicked {
                    self.restore_control_panel();
                }
            }
            _ => {}
        }
    }

    // --- Drawing ---

    fn handle_overlay_pointer(&mut self, output_id: u32, event: &PointerEvent) {
        let Some(overlay) = self.overlays.iter().find(|o| o.output_id == output_id) else {
            return;
        };
        let origin = overlay.canvas.origin();
        let point = Point::new(event.position.0 + origin.x, event.position.1 + origin.y);
        match event.kind {
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } if self.controller.is_drawing_active() => {
                self.cancel_stroke();
                if !self.controller.is_visible() {
                    // Never draw or erase out of sight.
                    self.toggle_visibility();
                }
                let live = LiveStroke::begin(self.controller.create_current_stroke(), point);
                let dirty = live.bounds();
                self.live = Some(live);
                self.refresh_live(dirty);
            }
            PointerEventKind::Motion { .. } => {
                if let Some(live) = &mut self.live {
                    let dirty = live.extend(point);
                    self.refresh_live(dirty);
                }
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                self.finish_stroke(point);
            }
            _ => {}
        }
    }

    // --- Keyboard (while the toolbar has the focus) ---

    pub(crate) fn handle_key(&mut self, event: &KeyEvent) {
        let Some(key) = key_name(event.keysym, event.raw_code) else {
            return;
        };
        let modifiers = [
            self.modifiers.ctrl,
            self.modifiers.shift,
            self.modifiers.alt,
            self.modifiers.logo,
        ];
        let pressed = |hotkey| hotkey_matches(hotkey, key, modifiers);
        if pressed(HotkeyDefaults::MINIMIZE) {
            self.minimize_to_floating();
        } else if pressed(HotkeyDefaults::QUIT_APP) {
            self.exit = true;
        } else if self.global_shortcuts_active {
            // The desktop portal delivers the remaining shortcuts.
        } else if pressed(HotkeyDefaults::TOGGLE_DRAW) {
            self.toggle_drawing();
        } else if pressed(HotkeyDefaults::TOGGLE_VISIBILITY) {
            self.toggle_visibility();
        } else if pressed(HotkeyDefaults::CLEAR) {
            self.clear_screen();
        } else if pressed(HotkeyDefaults::UNDO) {
            self.undo();
        } else if pressed(HotkeyDefaults::REDO) {
            self.redo();
        }
    }
}

/// X11 name of a pressed key, without prefix. On layouts without Latin letters, letters are
/// recognized by their position on a QWERTY keyboard.
fn key_name(keysym: Keysym, raw_code: u32) -> Option<&'static str> {
    const EVDEV_Q: u32 = 16;
    const EVDEV_M: u32 = 50;
    let is_latin = keysym.key_char().is_none_or(|c| c.is_ascii());
    match raw_code {
        EVDEV_Q if !is_latin => Some("Q"),
        EVDEV_M if !is_latin => Some("M"),
        _ => keysym.name().map(|name| name.trim_start_matches("XK_")),
    }
}

/// Whether `key` with the `[ctrl, shift, alt, meta]` modifiers is the shortcut written as `hotkey`.
fn hotkey_matches(hotkey: &str, key: &str, modifiers: [bool; 4]) -> bool {
    let mut parts: Vec<&str> = hotkey.split('+').collect();
    let name = parts.pop().unwrap_or_default();
    let expected = ["Ctrl", "Shift", "Alt", "Meta"].map(|modifier| parts.contains(&modifier));
    key.eq_ignore_ascii_case(name) && modifiers == expected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_follows_the_pointer_whichever_place_positions_refer_to() {
        let old = Point::new(100.0, 100.0);
        let new = Point::new(110.0, 100.0);
        let mut drag = ShellDrag::new(old, (50.0, 50.0));
        drag.track(old, (60.0, 50.0));
        assert_eq!(drag.target(), new);

        // The surface is moving to `new`; this position still refers to `old`…
        drag.previous_origin = Some(old);
        drag.track(new, (70.0, 50.0));
        assert_eq!(drag.target(), Point::new(120.0, 100.0));
        // …and this one already refers to `new`.
        drag.track(new, (70.0, 50.0));
        assert_eq!(drag.target(), Point::new(130.0, 100.0));
    }

    #[test]
    fn letters_are_found_on_every_layout() {
        assert_eq!(key_name(Keysym::q, 16), Some("q"));
        // AZERTY: the Latin letter wins over the position.
        assert_eq!(key_name(Keysym::a, 16), Some("a"));
        assert_eq!(key_name(Keysym::Cyrillic_shorti, 16), Some("Q"));
        assert_eq!(key_name(Keysym::Cyrillic_softsign, 50), Some("M"));
        assert_eq!(key_name(Keysym::F9, 67), Some("F9"));
    }

    #[test]
    fn hotkeys_need_the_exact_modifiers() {
        assert!(hotkey_matches("Ctrl+M", "m", [true, false, false, false]));
        assert!(!hotkey_matches("Ctrl+M", "m", [false, false, false, false]));
        assert!(!hotkey_matches("Ctrl+M", "M", [true, true, false, false]));
        assert!(hotkey_matches(
            "Ctrl+Shift+F9",
            "F9",
            [true, true, false, false]
        ));
        assert!(!hotkey_matches("F9", "F9", [false, true, false, false]));
        assert!(!hotkey_matches("F9", "F8", [false, false, false, false]));
        assert!(!hotkey_matches("F8", "F8", [false, false, true, false]));
        assert!(!hotkey_matches("Ctrl+Q", "q", [true, false, false, true]));
    }
}
