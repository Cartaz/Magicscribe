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
#[derive(Debug, Clone, Copy)]
pub struct ShellDrag {
    press: (f64, f64),
    moving: bool,
    /// Pointer offset not applied to the surface position yet.
    pending: (f64, f64),
}

impl ShellDrag {
    fn new(press: (f64, f64)) -> Self {
        Self {
            press,
            moving: false,
            pending: (0.0, 0.0),
        }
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

    fn drag_motion(&mut self, (x, y): (f64, f64)) {
        let Some(drag) = &mut self.drag else {
            return;
        };
        let delta = (x - drag.press.0, y - drag.press.1);
        if !drag.moving && delta.0.hypot(delta.1) >= DRAG_THRESHOLD_PX {
            drag.moving = true;
            self.dismiss_tooltip();
        }
        if let Some(drag) = &mut self.drag
            && drag.moving
        {
            drag.pending = delta;
            self.apply_drag();
        }
    }

    /// Moves the dragged surface, at most once per frame: positions reported in between still
    /// refer to its previous place.
    pub(crate) fn apply_drag(&mut self) {
        let Some(drag) = &mut self.drag else {
            return;
        };
        let (dx, dy) = (drag.pending.0.round(), drag.pending.1.round());
        let geom = &mut self.shell_geom;
        let (surface, x, y) = if let Some(control) = &mut self.control {
            (control, geom.control_x + dx, geom.control_y + dy)
        } else if let Some(floating) = &mut self.floating {
            (floating, geom.floating_x + dx, geom.floating_y + dy)
        } else {
            return;
        };
        if (dx == 0.0 && dy == 0.0) || !surface.shell.can_draw() {
            return;
        }
        drag.pending = (0.0, 0.0);
        if geom.control_visible {
            geom.move_control_to(x, y);
            surface.shell.set_position(geom.control_x, geom.control_y);
        } else {
            geom.move_floating_to(x, y);
            surface.shell.set_position(geom.floating_x, geom.floating_y);
        }
        surface.shell.commit_frame(&self.qh);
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
                        self.drag = Some(ShellDrag::new(event.position));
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
        } else if let Some(drag) = self.drag.take() {
            if drag.moving {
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
            } => self.drag = Some(ShellDrag::new(event.position)),
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } if self.drag.take().is_some_and(|drag| !drag.moving) => {
                self.restore_control_panel();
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

/// Whether `key` with the `[ctrl, shift, alt]` modifiers is the shortcut written as `hotkey`.
fn hotkey_matches(hotkey: &str, key: &str, modifiers: [bool; 3]) -> bool {
    let mut parts: Vec<&str> = hotkey.split('+').collect();
    let name = parts.pop().unwrap_or_default();
    let expected = ["Ctrl", "Shift", "Alt"].map(|modifier| parts.contains(&modifier));
    key.eq_ignore_ascii_case(name) && modifiers == expected
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(hotkey_matches("Ctrl+M", "m", [true, false, false]));
        assert!(!hotkey_matches("Ctrl+M", "m", [false, false, false]));
        assert!(!hotkey_matches("Ctrl+M", "M", [true, true, false]));
        assert!(hotkey_matches("Ctrl+Shift+F9", "F9", [true, true, false]));
        assert!(!hotkey_matches("F9", "F9", [false, true, false]));
        assert!(!hotkey_matches("F9", "F8", [false, false, false]));
        assert!(!hotkey_matches("F8", "F8", [false, false, true]));
    }
}
